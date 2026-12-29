//! Device-scoped poller for the fleet-policy domains this runner consumes:
//! `install_interception` (P3 + P4 of
//! `2026-06-08-fleet-policy-channel-redesign.md`), `fleet_resources` (Part B
//! item 3 of `2026-08-07-runner-resource-guard-and-session-protection.md`),
//! `plan_capture` (Phase 4 of `2026-08-10-plan-and-prompt-library-in-web.md`),
//! `account_selection_mode` (Phase 1 of
//! `2026-09-27-fleet-policy-domain-for-account-selection-mode.md`) and
//! `permission_auto_accept` (Phase 2 of
//! `2026-10-23-runner-sessions-stop-at-permission-dialogs-so-accept-them-by-default-with-a-tenant-switch`;
//! cache #6 below — an ANSWERED gate with coord-owned default).
//!
//! Coord exposes `GET /coord/fleet-policy?domain=<d>` (FleetPrincipal /
//! device-JWT gated) which returns the EFFECTIVE interception level resolved
//! for THIS device's tenant/fleet, alongside the tenant's §D1 fleet-resource
//! `controls` object:
//!
//! ```json
//! {"domain":"install_interception","effective_level":"off|observe|gate",
//!  "master_enabled":true,"resolved_scope":"...",
//!  "controls_available":true,
//!  "controls":{"min_free_bytes_sessions_host":3221225472, "...":null}}
//! ```
//!
//! This module owns FOUR process-global caches and one supervised background
//! loop that refreshes all of them every [`POLL_INTERVAL`]:
//!
//! 1. The `effective_level`, read SYNCHRONOUSLY (no app state, no async) by
//!    `install_effects_producer::post_run` via
//!    [`effective_install_intercept_mode`] — once per `POST /install-effects/run`
//!    request, then handed to `run_with_base` as an explicit argument — so the
//!    interception pre-call can make the per-install mode DYNAMIC (P4) rather
//!    than trusting the shim's spawn-time `QONTINUI_INSTALL_INTERCEPT_MODE` env.
//! 2. The tenant-wide **session-protection floors** ([`SessionFloors`], one set
//!    per lane), read just as synchronously by
//!    [`crate::resource_guard::effective_session_floors`] — which is on the
//!    spawn path, and therefore must never make a network call. The floors reach
//!    the gate as the *fleet default* term of
//!    `max(local override, fleet default, hardcoded default)`; the spawn path
//!    reads this cache and nothing else, so it produces a correct verdict with
//!    zero coord connectivity (the plan's local-first requirement, §Dependencies
//!    "Local-first requirement, restated"). A cache that is empty because coord
//!    was unreachable simply contributes no term.
//! 3. The tenant-wide **plan-capture level** (`off` | `record`), read just as
//!    synchronously by [`crate::terminal::runner_context`] — which renders the
//!    system-prompt briefing at spawn time and therefore must not make a network
//!    call either. At `record` (the resting value — the domain default when the
//!    tenant has said nothing, see below) the briefing gains the plan-library
//!    capture clause; at `off` (an explicit tenant row, or an unrecognised
//!    level) the clause is ABSENT.
//! 4. The tenant's **session-briefing documents** — coord prompt documents
//!    under kind [`BRIEFING_KIND`], read synchronously by
//!    [`crate::terminal::runner_context`] and by [`crate::mcp::ai_session`],
//!    which are the two places the runner injects a prompt of its own into a
//!    session. Unlike the three above, this cache is **persisted to disk** (see
//!    below) and is refreshed by ONE conditional LIST request per tick plus a
//!    body fetch only for a document whose `current_version` actually moved —
//!    coord implements `If-None-Match` on the list route only, so a steady
//!    state costs one 304 and nothing else. Plan
//!    `2026-08-20-runner-session-briefing-versioned-and-operator-editable`.
//!
//! Cache #8, the command-safety rewrite dial, is its own child module
//! ([`command_safety`]), polled by the same loop.
//!
//! ## Lifecycle parallel to `device_jwt_refresher`
//!
//! Mirrors `mcp::device_jwt_refresher`'s shape so the call sites read
//! consistently:
//!
//! - [`PollerState`] holds the `watch` shutdown channel + join handle.
//! - [`start_poller`] spawns the loop via `task_supervisor::spawn_supervised`
//!   so a panic self-heals (a dead poller would silently freeze BOTH caches —
//!   see the refresher's supervisor rationale).
//! - [`commands::auto_start_fleet_policy_poller`] is the idempotent boot entry
//!   wired beside `auto_start_device_jwt_refresher` in `mcp_api`.
//!
//! ## Fail-safe contract (D7)
//!
//! For the interception mode:
//!
//! - Before the FIRST successful poll, the cache reads **`off`** (NEVER gate).
//! - A poll ERROR (network / decode / non-2xx) keeps the LAST-GOOD value.
//! - A coord **404 / 401 / auth-required** resets the cache to **`off`** (the
//!   policy is absent or this device isn't authorized — never gate).
//! - If there is no device JWT yet (unpaired) the poll is SKIPPED quietly —
//!   no log spam — like the other daemons that no-op without a token.
//! - Degradation is logged ONCE (a level transition), not every tick.
//!
//! For the session floors, the SAME posture, with "no fleet opinion" playing
//! the role `off` plays above — it is the value that cannot make the runner do
//! anything it would not have done without this poller at all:
//!
//! - Before the FIRST successful poll the cache holds **no floors**, so the
//!   effective floor is `max(local override, hardcoded default)` exactly as it
//!   was before this poller existed.
//! - A poll ERROR keeps the LAST-GOOD floors.
//! - A coord **404 / 401 / auth-required** resets the cache to **no floors**.
//! - Unpaired ⇒ SKIPPED quietly, cache untouched.
//! - Degradation is logged ONCE, on a transition.
//! - An ABSENT control field (coord predates the columns, or the tenant never
//!   set one) contributes **NOTHING** — it is UNKNOWN, and UNKNOWN is not a
//!   value. It is never folded in as a confident `0`, because a zero floor
//!   disables the guard it names. This is the arm that runs TODAY: the columns
//!   ship in qontinui-web `sess_guard_01` and coord reads them in its own later
//!   PR, so until both land `controls` simply carries the six older §D1 fields
//!   and the four floor fields decode to `None`.
//!
//! For the plan-capture level the posture is DIFFERENT: the default is
//! **`record`**, not `off`. Plan capture is on unless the tenant has said
//! otherwise — operator decision 2026-09-24 ("plan_capture should be on by
//! default"), and the same default coord's resolver already answers for a
//! tenant with no row (`qontinui-coord` `fleet_policy.rs`
//! `PLAN_CAPTURE_DEFAULT = "record"`), so runner and coord agree on what
//! "unconfigured" means. Before that decision the runner's own fallback was
//! `off`, so a runner that could not reach coord (no live device JWT, polls
//! failing) sat CLOSED forever for a tenant that had never turned capture off.
//!
//! - Before the FIRST successful poll the cache reads **`record`** — the
//!   domain default ([`PLAN_CAPTURE_DEFAULT_LEVEL`]).
//! - An authoritative no-row answer (`resolved_scope: "none"`) ⇒ **`record`**.
//! - An explicit row answering `off` ⇒ **`off`**. A tenant that turned capture
//!   off always wins over the default.
//! - A poll ERROR keeps the LAST-GOOD level (no write) — and that includes a
//!   **401** and a **404**. Neither is a statement about the tenant's policy:
//!   a 401 is a credential failure, and current coord never answers 404 for
//!   "no row" (that is a 2xx with `resolved_scope: "none"`), so a 404 means a
//!   route that is not mounted, a wrong base URL, or a load balancer mid-deploy.
//!   Resetting on it would flip an explicit `off` back to `record`.
//! - The DATA WRITE paths (the body sync's capture gate and the loopback write
//!   door) additionally require an AUTHORITATIVE answer — a 2xx, explicit row
//!   or no-row — in THIS process ([`plan_capture_answered`]). The default
//!   `record` is enough to put the capture clause in a session prompt, but not
//!   to push every plan body on a cold start before coord has had the chance to
//!   say the tenant turned capture off. See [`plan_capture_verdict`].
//! - Unpaired ⇒ SKIPPED quietly, cache untouched.
//! - Any explicit level that is not exactly `record` (including `observe`,
//!   `gate`, a typo, or an empty string) normalizes to `off`
//!   ([`PLAN_CAPTURE_UNRECOGNISED_LEVEL`]): an unidentifiable explicit value is
//!   not the no-row case, so it neither authorizes capture nor inherits the
//!   default.
//! - Degradation is logged ONCE, on a transition.
//! - A poisoned lock reads the domain default, `record` — a lock we cannot
//!   read carries no tenant answer, which is exactly the no-information case
//!   the default exists for.
//!
//! For the session-briefing documents, the SAME posture with the compiled-in
//! **builtin** playing the safe role — it is the text the runner injected
//! before this cache existed, so falling back to it cannot make the runner do
//! anything new:
//!
//! - Before the FIRST successful poll ⇒ the **persisted last-good** if the
//!   store file has one, else the **builtin**. The persisted body is labelled
//!   `cached … (stale)` on the provenance line until a poll confirms it — the
//!   runner never claims `coord` for text it has not checked in this process.
//! - A poll ERROR (network / decode / a 2xx with no body) ⇒ **last-good**.
//! - A document coord's LIST does not serve this device ⇒ its cached body is
//!   DROPPED and the **builtin** renders.
//! - A coord **404 / 403** ⇒ the cached body is DROPPED and the **builtin**
//!   renders. The document is absent, or it is not this device's to read;
//!   either way the runner must not serve a guessed or another tenant's text.
//!   404 is the normal answer until coord's half of the plan ships, so it logs
//!   at `info`.
//! - A coord **401** ⇒ **last-good**, NOT a reset. 401 is a statement about
//!   the CREDENTIAL, not the document: device JWTs live ~4h and the token check
//!   before the fetch only proves a bearer exists. Resetting on it would let a
//!   token blip rewrite the on-disk store empty and permanently lose the
//!   tenant's edited briefing.
//! - Unpaired ⇒ SKIPPED quietly, cache untouched.
//! - A **poisoned lock** ⇒ the reader returns `None` ⇒ **builtin**.
//! - A body that fails the RENDER-TIME guard
//!   ([`crate::mcp::session_briefing::validate_body`]) ⇒ **builtin**, labelled
//!   `builtin-fallback (rejected coord v<N>)`. Coord validates the same things
//!   at write time; this end is what keeps a structural guarantee in the
//!   process that actually builds the prompt.
//! - Degradation is logged ONCE, on a transition, PER DOCUMENT.
//!
//! For the account-selection mode (the fifth cache,
//! [`fleet_account_selection_mode`]) the safe value is **no fleet opinion**
//! (`None`): the machine's own local mode governs, exactly as it did before
//! this domain existed.
//!
//! - Before the FIRST successful poll ⇒ `None`.
//! - A poll ERROR ⇒ the LAST-GOOD value is kept.
//! - A coord **404** ⇒ reset to `None`.
//! - A coord **401** ⇒ the LAST-GOOD value is kept: it is a statement about the
//!   device credential, not the tenant's policy, and resetting on it would flip
//!   every unpinned machine between the fleet mode and its local mode each
//!   time a device JWT lapses (the same reasoning as plan capture's 401 arm).
//! - A 2xx NO-ROW answer (`resolved_scope == "none"`) ⇒ `None`: coord's
//!   domain default for an unlisted domain is `off`, which is not a mode.
//! - Any level that is not an `AccountSelectionMode` wire spelling
//!   (`AccountSelectionMode::ALL`) ⇒ `None`.
//! - Unpaired ⇒ SKIPPED quietly, cache untouched.
//! - A poisoned lock ⇒ `None`.
//!
//! A `Some` fleet value is FORCE-APPLIED over the local mode unless the machine
//! is pinned — [`crate::claude_accounts::resolve_selection_mode`] owns that
//! rule; this module only caches the fleet's half of it.
//!
//! **Disk persistence is PER RUNNER INSTANCE.** The store lives in the
//! directory [`crate::settings::resolve_config_dir`] names — the NON-creating
//! resolver, because every door into the cache is a read (see
//! [`briefing_store_path`]) — which honours `$QONTINUI_CONFIG_DIR`, a variable
//! the supervisor sets per spawned runner. So "a restart does not
//! silently revert a tenant's edited briefing" holds for a given instance, and
//! a freshly spawned temp/secondary runner legitimately starts on the builtin
//! until its first poll. It is not machine-wide state.

use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::time::Duration;

use tokio::sync::{watch, Mutex};
use tracing::{info, warn};

use crate::mcp::types::ApiState;
use crate::settings::AccountSelectionMode;

pub(crate) mod command_safety;
pub(crate) use qontinui_runner_lib::plan_workunit_adapter::trigger::CaptureVerdict;

/// How often the loop refreshes the cached effective level. 45s sits in the
/// 30–60s window the plan specifies — long enough to not hammer coord, short
/// enough that an operator flipping the fleet policy sees it take effect on
/// already-injected terminals within a minute.
const POLL_INTERVAL: Duration = Duration::from_secs(45);

/// The fleet-policy domain carrying the install-interception level.
const DOMAIN: &str = "install_interception";

/// The fleet-policy domain that OWNS the §D1 fleet-resource `controls` object,
/// including the four session-protection floors this poller caches
/// (`qontinui-coord/src/fleet_policy.rs`, `CONTROLS_DOMAIN`).
///
/// Polled as a SECOND request per tick rather than read off the
/// `install_interception` response. Coord's `read_controls` today answers with
/// the tenant's controls row whichever domain was asked for — but that is a
/// property of coord's current implementation, not of the wire contract, and it
/// is not something a cache on the spawn path should depend on. Asking the
/// domain that owns the columns keeps the request self-describing and keeps this
/// cache correct if coord ever scopes the controls read to its own domain. The
/// cost is one extra GET per [`POLL_INTERVAL`].
const CONTROLS_DOMAIN: &str = "fleet_resources";

/// The fleet-policy domain carrying the plan/prompt **capture** level
/// (`2026-08-10-plan-and-prompt-library-in-web.md` Phase 4, D4).
///
/// `coord.fleet_runtime_policy.domain` is plain `TEXT` with no enum, no CHECK
/// and no coord-side allowlist (qontinui-web's
/// `fleet_policy_01_coord_fleet_runtime_policy.py` creates the column; coord's
/// only `req.domain ==` comparison is an advisory soak branch scoped to
/// `install_interception`), so a third domain is **data, not schema** — nothing
/// ships in coord for this.
///
/// Scope band is **tenant-wide**: the clause is baked into the briefing once per
/// session at spawn time, and a session is not repo-scoped, so a `repo` band
/// would have no resolvable `scope_key` at the moment the decision is made.
const PLAN_CAPTURE_DOMAIN: &str = "plan_capture";

/// The fail-safe default: every read before the first success, and every
/// reset on a 404/401/auth-required, collapses to this. NEVER `gate`.
const DEFAULT_MODE: &str = "off";

/// The only level that TURNS PLAN CAPTURE ON. The domain's vocabulary is
/// two-valued (`off` | `record`); every other explicit level normalizes to
/// [`PLAN_CAPTURE_UNRECOGNISED_LEVEL`].
///
/// `pub(crate)` because [`crate::terminal::runner_context`] compares the cached
/// level against it to decide whether to append the capture clause. The word is
/// the contract between the normalizer that WRITES the cache and the briefing
/// that READS it, so it has exactly one definition rather than a matching pair
/// that a rename could silently split.
pub(crate) const PLAN_CAPTURE_RECORD: &str = "record";

/// The DOMAIN DEFAULT for [`PLAN_CAPTURE_DOMAIN`]: what the cache holds when
/// the tenant has said nothing — before the first successful poll, on an
/// authoritative no-row answer, and behind a poisoned lock.
/// `record`, per the operator decision of 2026-09-24 and matching coord's own
/// `PLAN_CAPTURE_DEFAULT = "record"`, so runner and coord agree.
const PLAN_CAPTURE_DEFAULT_LEVEL: &str = PLAN_CAPTURE_RECORD;

/// What an UNRECOGNISED explicit level normalizes to: `off`. Deliberately NOT
/// [`PLAN_CAPTURE_DEFAULT_LEVEL`] — coord answering a value we cannot identify
/// is not the "tenant said nothing" case, and a level we cannot read is never
/// an authorization to capture. Spelled separately from [`DEFAULT_MODE`] too:
/// the two domains' `off` merely coincide.
const PLAN_CAPTURE_UNRECOGNISED_LEVEL: &str = "off";

/// The fleet-policy domain carrying the fleet's Claude **account-selection
/// mode** (plan `2026-09-27-fleet-policy-domain-for-account-selection-mode`).
///
/// Data, not schema, for the same reason as [`PLAN_CAPTURE_DOMAIN`]: coord's
/// `domain` column is plain `TEXT` with no allowlist, and `put_fleet_policy`
/// does not validate `level`, so `highest_expected_usage` is stored as-is.
///
/// Its vocabulary is [`AccountSelectionMode::as_str`]'s wire spellings
/// ([`AccountSelectionMode::ALL`]);
/// its resting value is NO fleet opinion (`None`), not a mode — see
/// [`normalize_account_selection_level`]. Scope band is **tenant-wide**: the
/// mode is a machine-global fact (it lives in `claude-accounts.json`), and a
/// machine is not repo-scoped.
const ACCOUNT_SELECTION_DOMAIN: &str = "account_selection_mode";

// ===========================================================================
// Process-global cache
// ===========================================================================

/// The cached effective interception mode (`off` | `observe` | `gate`).
/// `RwLock<String>` behind a `OnceLock` — `once_cell` is already a dep, but
/// `std::sync::OnceLock` is in std since 1.70 and is the same idiom the
/// `device_jwt_refresher::commands` holder uses, so we stay consistent.
static EFFECTIVE_MODE: OnceLock<RwLock<String>> = OnceLock::new();

fn cache() -> &'static RwLock<String> {
    EFFECTIVE_MODE.get_or_init(|| RwLock::new(DEFAULT_MODE.to_string()))
}

/// Read the current effective install-interception mode. Returns `"off"`
/// until the first successful poll (and after any auth/absent reset).
///
/// SYNCHRONOUS + lock-only — safe to call on the request path:
/// `install_effects_producer::post_run` reads it once per
/// `POST /install-effects/run` request, ahead of its first await, and hands the
/// value to `run_with_base`. A poisoned lock degrades fail-safe to `"off"`.
pub fn effective_install_intercept_mode() -> String {
    cache()
        .read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| DEFAULT_MODE.to_string())
}

/// Overwrite the cached mode. Internal — only the poll loop calls this.
fn set_mode(mode: &str) {
    if let Ok(mut g) = cache().write() {
        *g = mode.to_string();
    }
}

// ===========================================================================
// Process-global cache #2 — the tenant-wide session-protection floors
// ===========================================================================

/// The fleet's session-protection floors for ONE lane, in bytes.
///
/// Both fields are `Option` and the `None` arm is the whole point: it means the
/// fleet has **no opinion**, which is what an absent column, an unprovisioned
/// coord, an unreachable coord and an unpaired runner all produce. `None` folds
/// into [`crate::resource_guard::merge_floors`] as *nothing*, never as `0` — a
/// zero floor disables the guard it names, so rendering UNKNOWN as zero would
/// turn a missing fleet term into a silently disabled protection.
///
/// The quantity is lane-specific and the lanes are NEVER summed or substituted
/// for one another (`fleet::resource_sample`'s module docs): the host figure is
/// Windows free commit, the WSL figure is that VM's available memory. A gate
/// judging a host reading must compare it against the host floor or against
/// nothing at all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SessionFloors {
    /// Warn floor — below this, starting another interactive session is
    /// discouraged but allowed.
    pub(crate) warn_free_bytes: Option<u64>,
    /// Critical floor — below this, a new spawn is refused by default (always
    /// overridable at the point of refusal).
    pub(crate) critical_free_bytes: Option<u64>,
    /// Warn CEILING on the runner process's OS thread count — above this,
    /// starting another session is discouraged but allowed.
    ///
    /// **Currently DORMANT: coord publishes no thread column, so this is always
    /// `None`.** Nothing coord-side was changed to land it; the wire type below
    /// is a permissive response subset whose every field is an
    /// `Option` with a `#[serde(default)]`, so the two column names decode to
    /// `None` against today's payload and would start carrying a value the day
    /// coord adds them, with no runner change. Until then the thread lane's
    /// effective ceiling folds to `min(local, hardcoded)` — exactly the
    /// fail-safe this poller documents for every other term it caches.
    ///
    /// `u32` rather than `u64`: a thread count that needs more than 32 bits is
    /// not a configuration, it is a decode error. The narrowing happens once,
    /// in [`thread_ceiling`].
    pub(crate) warn_thread_count: Option<u32>,
    /// Critical CEILING on the runner process's OS thread count — above this a
    /// new spawn is refused by default. Dormant for the same reason as
    /// [`Self::warn_thread_count`].
    pub(crate) critical_thread_count: Option<u32>,
}

/// Both lanes' floors, as one cached value so a poll swaps them atomically and
/// a reader can never see the host lane from one poll beside the WSL lane from
/// another.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SessionFloorsByLane {
    host: SessionFloors,
    wsl: SessionFloors,
    /// The process-wide thread lane. It carries ONLY the two thread fields —
    /// there is no such thing as "free commit on the threads lane" — and the
    /// two memory lanes carry only the two byte fields, for the mirror reason.
    /// One struct for all three because a lane's limits are looked up by name
    /// through [`SessionFloorsByLane::for_lane`], and a per-lane type would
    /// make that lookup return three different things.
    threads: SessionFloors,
}

impl SessionFloorsByLane {
    /// The floors for `lane`, or NO floors for a lane name this runner does not
    /// know. Fail-safe: an unrecognised lane is UNKNOWN, and the one thing that
    /// must never happen is judging one lane's reading against another lane's
    /// floor. The names come from [`crate::fleet::resource_sample::Lane`] rather
    /// than from literals here so the vocabulary has exactly one home.
    fn for_lane(&self, lane: &str) -> SessionFloors {
        use crate::fleet::resource_sample::Lane;
        if lane == Lane::Host.as_str() {
            self.host
        } else if lane == Lane::Wsl.as_str() {
            self.wsl
        } else if lane == Lane::Threads.as_str() {
            self.threads
        } else {
            SessionFloors::default()
        }
    }
}

/// The cached fleet floors. Resting value is `Default` — every field `None`,
/// i.e. "the fleet has said nothing", which is the fail-safe value in exactly
/// the sense [`DEFAULT_MODE`] is: it cannot make the runner do anything it
/// would not do with this poller switched off entirely.
static SESSION_FLOORS: OnceLock<RwLock<SessionFloorsByLane>> = OnceLock::new();

fn floors_cache() -> &'static RwLock<SessionFloorsByLane> {
    SESSION_FLOORS.get_or_init(|| RwLock::new(SessionFloorsByLane::default()))
}

/// Read the fleet's cached session floors for `lane`.
///
/// SYNCHRONOUS + lock-only, like [`effective_install_intercept_mode`] — this is
/// called from [`crate::resource_guard::probe_for_spawn`], which runs
/// immediately before a PTY is opened and must not do I/O of any kind. A
/// poisoned lock degrades to "no floors", the same fail-safe the initial value
/// carries.
pub(crate) fn fleet_session_floors(lane: &str) -> SessionFloors {
    floors_cache()
        .read()
        .map(|g| g.for_lane(lane))
        .unwrap_or_default()
}

/// Overwrite the cached floors. Internal — only the poll loop calls this.
fn set_floors(floors: SessionFloorsByLane) {
    if let Ok(mut g) = floors_cache().write() {
        *g = floors;
    }
}

/// Everything this poller caches from one [`CONTROLS_DOMAIN`] answer: the
/// session floors, the `osHealth` thresholds and the workload-census switch.
/// One value so a poll applies all three from the same response.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FleetResourceControls {
    floors: SessionFloorsByLane,
    /// The `osHealth` thresholds from the same controls object.
    /// Boxed: the eight optional thresholds would otherwise make every
    /// `ControlsOutcome` (and the last-logged copy) 128 bytes wider.
    os_health: Box<crate::os_health::OsHealthControls>,
    /// The tenant's `workload_census_enabled` control (plan
    /// `2026-10-01-fleet-capacity-page-finds-the-bottleneck-and-the-idle-hardware`,
    /// Decision 6), as this answer stated it — or that it could not.
    workload_census: CensusSwitchAnswer,
}

/// What one 2xx [`CONTROLS_DOMAIN`] answer said about the workload-census
/// switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CensusSwitchAnswer {
    /// Coord read its control columns and stated the switch. Tri-state on the
    /// wire; only an explicit `false` turns the census off — absent / NULL / a
    /// non-boolean value is "no opinion", and the census ships enabled.
    Stated(Option<bool>),
    /// Coord answered 2xx but could not read its control columns
    /// (`controls_available: false`, or no `controls` object at all). That is
    /// UNKNOWN, not "no opinion": coord's refuse-on-miss obligation exists so
    /// an unreadable switch is never reported as an unset one, and folding it
    /// into `Stated(None)` would lift a tenant's explicit `off`.
    Unreadable,
}

/// The cached `workload_census_enabled` control. Resting value `None` — no
/// fleet opinion, which leaves the census ON.
static WORKLOAD_CENSUS_ENABLED: OnceLock<RwLock<Option<bool>>> = OnceLock::new();

fn workload_census_cache() -> &'static RwLock<Option<bool>> {
    WORKLOAD_CENSUS_ENABLED.get_or_init(|| RwLock::new(None))
}

/// Whether the tenant allows the workload class census
/// ([`crate::fleet::workload_census`]). `false` once coord has explicitly
/// answered `workload_census_enabled: false`, and from then on until coord
/// answers otherwise — an auth/absent reset does not lift it (see
/// [`next_workload_census_switch`]). A tenant that never answered, and a
/// poisoned lock, leave the census on.
pub(crate) fn fleet_workload_census_enabled() -> bool {
    workload_census_cache()
        .read()
        .map(|g| *g != Some(false))
        .unwrap_or(true)
}

fn workload_census_switch() -> Option<bool> {
    workload_census_cache().read().map(|g| *g).unwrap_or(None)
}

fn set_workload_census_enabled(v: Option<bool>) {
    if let Ok(mut g) = workload_census_cache().write() {
        *g = v;
    }
}

/// The cached workload-census switch after one controls poll. PURE.
///
/// Only an ANSWER changes an opinion. A 2xx that READ the controls replaces it
/// with whatever coord stated (a cleared row is "no opinion", which is on). A
/// 2xx whose controls were unreadable ([`CensusSwitchAnswer::Unreadable`]) and
/// a 401 / 404 say nothing about the tenant's choice — coord's columns are
/// unreadable, the device lost its credential, or the route moved — so they
/// clear a `true` (on either way) but KEEP an explicit `false`: resetting it
/// would start collecting on a tenant that switched the census off. Skipped /
/// Kept leave it as it was, like every other control.
fn next_workload_census_switch(prev: Option<bool>, outcome: &ControlsOutcome) -> Option<bool> {
    match outcome {
        ControlsOutcome::Updated(controls) => match controls.workload_census {
            CensusSwitchAnswer::Stated(v) => v,
            CensusSwitchAnswer::Unreadable => prev.filter(|on| !*on),
        },
        ControlsOutcome::Reset(_) => prev.filter(|on| !*on),
        ControlsOutcome::SkippedNoJwt | ControlsOutcome::Kept(_) => prev,
    }
}

// ===========================================================================
// Process-global cache #7 — the capacity-model dial (D9)
// ===========================================================================
//
// Numbered #7 though it sits here: it is read off the same `fleet_resources`
// answer as the floors above (cache #2), so it lives beside them.
//
// The dial is plan `2026-11-05-one-free-resource-model-places-sessions-builds-and-ci`
// D9: `capacity_model_mode` (`off` | `enforce`) and the consumers switched
// off, which coord resolves into one `capacity_model` block on every
// `GET /coord/fleet-policy` answer (qontinui-coord
// `fleet_policy_capacity_model.rs` `CapacityModelDial::view`:
// `{mode, mode_source, off_consumers, ignored_off_consumers,
// permitted_consumers, consumers}`). The runner does not interpret it: it
// hands the block on exactly as coord served it (the runner's loopback route
// `GET /fleet/capacity` serves it to local tools), and each consumer reads its
// own name in `permitted_consumers`.
//
// D9's fail-safe is the consumer's, and this cache holds the half of it a
// cache can: a dial is recorded only from a 2xx that CARRIED one. Coord serves
// `capacity_model: null` whenever it could not read the dial, and that is no
// reading — D9 forbids resolving an unread dial to NULL's `enforce` — so it,
// a failed poll, a 401/404 and an unpaired skip all leave the last good dial
// standing. Before the first one the cache is empty, which a consumer reads as
// UNKNOWN and so keeps its legacy reader.
//
// Keeping the last good dial means a dial can be old, so it is never handed on
// without its age: `capacity_model_view` serves it with `read_at` and
// `age_secs`, and a consumer that wants a staleness rule reads them there.

/// One recorded dial: the block as coord served it, which coord served it,
/// and when it was read.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CapacityModelReading {
    /// The `capacity_model` block, unchanged.
    pub(crate) dial: serde_json::Value,
    /// The coord base the controls poll that carried it dialled
    /// (`fetch_fleet_policy`'s `coord_base_with_source`).
    pub(crate) coord_base: String,
    /// When the poll that carried it was answered.
    pub(crate) read_at: chrono::DateTime<chrono::Utc>,
}

impl CapacityModelReading {
    /// Seconds from `read_at` to `now`, to the millisecond; 0 for a `now`
    /// before it (a wall clock stepped back).
    pub(crate) fn age_secs(&self, now: chrono::DateTime<chrono::Utc>) -> f64 {
        (now - self.read_at).num_milliseconds().max(0) as f64 / 1000.0
    }
}

static CAPACITY_MODEL: OnceLock<RwLock<Option<CapacityModelReading>>> = OnceLock::new();

fn capacity_model_cache() -> &'static RwLock<Option<CapacityModelReading>> {
    CAPACITY_MODEL.get_or_init(|| RwLock::new(None))
}

/// The last capacity-model dial coord served this process, or `None` before
/// the first: UNKNOWN, never a default dial. A poisoned lock is read through,
/// since a reading is replaced whole and is never left half-written.
/// SYNCHRONOUS + lock-only, like the other caches here.
pub(crate) fn capacity_model_dial() -> Option<CapacityModelReading> {
    capacity_model_cache()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// The dial as it is served beside a capacity read, at `now`:
/// `{"state":"known","value":<the block, unchanged>,"coord_base":<the coord
/// that served it>,"read_at":<RFC 3339>,"age_secs":<f64>}`, or `{"state":"unknown","reason":…}` before the first
/// dial-carrying answer — which a consumer reads as "keep the legacy reader",
/// never as a default dial. The age is there because the last good dial is
/// kept however old it gets (D9), so a stale one is visible, not hidden.
pub(crate) fn capacity_model_view(now: chrono::DateTime<chrono::Utc>) -> serde_json::Value {
    dial_view(capacity_model_dial(), now)
}

/// [`capacity_model_view`] of `reading`. PURE.
pub(crate) fn dial_view(
    reading: Option<CapacityModelReading>,
    now: chrono::DateTime<chrono::Utc>,
) -> serde_json::Value {
    match reading {
        Some(r) => serde_json::json!({
            "state": "known",
            "coord_base": r.coord_base,
            "read_at": r.read_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "age_secs": r.age_secs(now),
            "value": r.dial,
        }),
        None => serde_json::json!({
            "state": "unknown",
            "reason": "this runner's fleet-policy poller has not read the capacity-model dial \
                       (GET /coord/fleet-policy?domain=fleet_resources) yet: unpaired, coord \
                       unreachable, or coord could not read the dial — keep the legacy reader",
        }),
    }
}

/// The dial a `fleet_resources` answer carries: its `capacity_model` block
/// when that is an object. `null` (coord could not read the dial), an absent
/// field (a coord that predates the dial) and any other shape carry none.
/// PURE.
fn capacity_model_from(body: &FleetPolicyResponse) -> Option<&serde_json::Value> {
    body.capacity_model.as_ref().filter(|d| d.is_object())
}

/// Record `dial`, served by the coord at `coord_base`, as the last good one.
/// Internal — only the controls poll calls this, and only with a dial a 2xx
/// carried.
fn record_capacity_model(dial: &serde_json::Value, coord_base: &str) {
    record_dial_in(capacity_model_cache(), dial, coord_base);
}

/// [`record_capacity_model`] into `cache` (a test's own, so it never touches
/// the process-global one other tests read).
fn record_dial_in(
    cache: &RwLock<Option<CapacityModelReading>>,
    dial: &serde_json::Value,
    coord_base: &str,
) {
    *cache.write().unwrap_or_else(|e| e.into_inner()) = Some(CapacityModelReading {
        dial: dial.clone(),
        coord_base: coord_base.to_string(),
        read_at: chrono::Utc::now(),
    });
}

// ===========================================================================
// Process-global cache #3 — the tenant-wide plan-capture level
// ===========================================================================

/// The cached plan-capture level (`off` | `record`).
static PLAN_CAPTURE_LEVEL: OnceLock<RwLock<String>> = OnceLock::new();

/// The cache's INITIAL value, as a named function rather than an inline
/// closure. This is the single most consequential expression in the module —
/// it decides what a runner that has never reached coord puts in a system
/// prompt — so it is callable from a test, which an inline closure is not.
fn new_plan_capture_cache() -> RwLock<String> {
    RwLock::new(PLAN_CAPTURE_DEFAULT_LEVEL.to_string())
}

fn plan_capture_cache() -> &'static RwLock<String> {
    PLAN_CAPTURE_LEVEL.get_or_init(new_plan_capture_cache)
}

/// Read a cached level, degrading a POISONED lock to `fallback`. PURE apart
/// from the lock read, and named rather than inlined so a test can drive the
/// poison arm through the SHIPPING expression, against a throwaway lock, rather
/// than asserting about a copy of it.
fn read_cached_level(cache: &RwLock<String>, fallback: &str) -> String {
    cache
        .read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| fallback.to_string())
}

/// Read the current effective plan-capture level. Returns the domain default,
/// `"record"`, until the first successful poll (and after a no-row answer); an
/// explicit `off` row (or an unrecognised level) is the only way it reads
/// `"off"`. This is what the SESSION PROMPT clause reads; the data write paths
/// read [`plan_capture_verdict`] instead.
///
/// SYNCHRONOUS + lock-only — safe to call from
/// [`crate::terminal::runner_context`], which renders the spawn-time briefing
/// and must not do I/O. A poisoned lock reads the domain default, `"record"`.
///
/// `pub(crate)` rather than `pub`: the level is only meaningful next to
/// [`PLAN_CAPTURE_RECORD`], which is also crate-visible, so exporting the
/// reader without the vocabulary would hand a caller a string it cannot
/// correctly compare.
pub(crate) fn effective_plan_capture_level() -> String {
    read_plan_capture_level(plan_capture_cache())
}

/// The body of [`effective_plan_capture_level`] over any lock, so a test can
/// poison a throwaway lock and still exercise the SHIPPING fallback.
fn read_plan_capture_level(cache: &RwLock<String>) -> String {
    read_cached_level(cache, PLAN_CAPTURE_DEFAULT_LEVEL)
}

/// Whether THIS process has received an AUTHORITATIVE plan-capture answer from
/// coord — a 2xx, whether an explicit row or the no-row default. Never reset:
/// once coord has answered, later failures keep last-good, so the cached level
/// is a real answer from then on.
static PLAN_CAPTURE_ANSWERED: AtomicBool = AtomicBool::new(false);

/// See [`PLAN_CAPTURE_ANSWERED`]. Lock-free, safe on any path.
pub(crate) fn plan_capture_answered() -> bool {
    PLAN_CAPTURE_ANSWERED.load(Ordering::Acquire)
}

fn set_plan_capture_answered(answered: bool) {
    PLAN_CAPTURE_ANSWERED.store(answered, Ordering::Release);
}

/// Whether `outcome` is an AUTHORITATIVE plan-capture answer — one that marks
/// [`PLAN_CAPTURE_ANSWERED`]. PURE. Only a 2xx is: an explicit row
/// (`Updated`) or coord's no-row default (`UpdatedNoRow`). A kept failure, a
/// skip while unpaired, and a reset (never produced for this domain) say
/// nothing about the tenant.
fn is_authoritative_plan_capture_answer(outcome: &PollOutcome) -> bool {
    matches!(outcome, PollOutcome::Updated(_) | PollOutcome::UpdatedNoRow)
}

/// What the tenant dial says about the DATA WRITE paths — the body sync's push
/// and the plan-library write door. PURE.
///
/// Stricter than "the level reads `record`": it also requires an authoritative
/// answer in this process. The level's `record` default is the operator's
/// on-by-default decision (2026-09-24), but on a cold start it is a GUESS, and
/// the write paths are the ones a wrong guess cannot take back — the body
/// sync's first cycle pushes every plan under the scan roots. A tenant that set
/// `off` must never have its plans pushed in the window before the first poll
/// answers, so those paths wait for coord; the session-prompt clause does not.
fn plan_capture_verdict_from(answered: bool, level: &str) -> CaptureVerdict {
    if !answered {
        CaptureVerdict::Unanswered
    } else if level == PLAN_CAPTURE_RECORD {
        CaptureVerdict::Open
    } else {
        CaptureVerdict::Closed
    }
}

/// The write-path verdict right now. Reads the answered flag FIRST (Acquire),
/// then the level through [`write_path_plan_capture_level`], whose poison
/// fallback is `off` — so a poisoned lock after an explicit `off` cannot
/// reopen writes. Lock-only, safe on any path.
pub(crate) fn plan_capture_verdict() -> CaptureVerdict {
    let answered = plan_capture_answered();
    plan_capture_verdict_from(answered, &write_path_plan_capture_level())
}

/// The level as the WRITE paths read it: same cache, but a poisoned lock reads
/// [`PLAN_CAPTURE_UNRECOGNISED_LEVEL`] (`off`) rather than the `record`
/// default. The prompt clause may fall back to the default; a publish may not,
/// because the value the poison hides may be an explicit `off`.
fn write_path_plan_capture_level() -> String {
    read_write_path_level(plan_capture_cache())
}

/// The body of [`write_path_plan_capture_level`] over any lock, for tests.
fn read_write_path_level(cache: &RwLock<String>) -> String {
    read_cached_level(cache, PLAN_CAPTURE_UNRECOGNISED_LEVEL)
}

/// Overwrite the cached plan-capture level. Internal — only the poll loop calls
/// this (and the test guard below).
fn set_plan_capture_level(level: &str) {
    if let Ok(mut g) = plan_capture_cache().write() {
        *g = level.to_string();
    }
}

/// The `resolved_scope` coord reported beside the level on the LAST successful
/// plan-capture poll — [`RESOLVED_SCOPE_NONE`] (no row; coord's domain default
/// applied), `tenant`, `fleet`, … — or `None` until a poll has answered. Cached
/// beside the level (same `RwLock` idiom) so the plan-library door's reads can
/// advertise it as `writeDialScope` (plan 2026-09-03-…-on-by-default Phase 2).
static PLAN_CAPTURE_SCOPE: OnceLock<RwLock<Option<String>>> = OnceLock::new();

fn plan_capture_scope_cache() -> &'static RwLock<Option<String>> {
    PLAN_CAPTURE_SCOPE.get_or_init(|| RwLock::new(None))
}

/// The scope of the last successful plan-capture poll, `None` until one has
/// answered (or on a poisoned lock — UNKNOWN, never a made-up scope).
pub(crate) fn effective_plan_capture_scope() -> Option<String> {
    plan_capture_scope_cache()
        .read()
        .ok()
        .and_then(|g| g.clone())
}

fn set_plan_capture_scope(scope: Option<String>) {
    if let Ok(mut g) = plan_capture_scope_cache().write() {
        *g = scope;
    }
}

/// The `resolved_scope` coord answers when NO policy row exists for the
/// domain and its domain default applied (`resolve_effective`'s no-row arm,
/// coord#1745). Opaque text on the wire, so it is pinned here once.
const RESOLVED_SCOPE_NONE: &str = "none";

/// Test-only RAII pin over EVERY process-global this module publishes onto the
/// spawn path: the plan-capture level and the session-briefing cache.
///
/// Two jobs, both of which a bare setter got wrong:
///
/// 1. It SERIALIZES. The state is process-global, so two tests pinning it
///    concurrently under cargo's thread pool would decide each other's outcome.
///    The mutex lives HERE, beside the caches, so every module that pins them
///    shares one — a mutex private to `terminal::tests` cannot be taken by
///    `agent_runtime`'s briefing test, which renders the same string.
/// 2. It RESTORES on `Drop`, so a FAILING assertion (which panics past any
///    trailing restore statement) cannot leak `record` — or somebody's planted
///    briefing body — into the next test and turn one real failure into a
///    cascade. Poisoning is deliberately absorbed for the same reason: the
///    guard's whole point is that the next test starts from the fail-safe
///    values whatever happened to the last one.
///
/// The BRIEFING cache is covered by the same guard rather than a second one on
/// purpose: `runner_context` reads both in a single render, so two independent
/// locks would let one test's level sit beside another test's briefing.
///
/// **It sits UNDER `env_lock` in the test-lock hierarchy.** Acquiring the pin
/// takes `crate::test_env::env_lock()` FIRST and holds it for the pin's life
/// (field `1`). `env_lock` is reentrant per thread, so a test may take the pin
/// and `env_lock` / `isolated_ambient()` in EITHER order: whichever it takes
/// second nests on the env lock it already holds. Before this, the pin was a
/// sibling of `env_lock` taken in both orders across the crate — 25
/// `plan_library` tests pin-then-env, four `terminal` / `agent_runtime` tests
/// env-then-pin — an AB/BA cycle that hung `cargo test` whenever two of them
/// overlapped. Plan
/// `2026-10-02-plan-capture-test-pin-and-env-lock-are-taken-in-opposite-orders-so-one-cargo-test-run-can-deadlock`;
/// `env_test_lock_hierarchy_guard.rs` enforces the shape for every test lock.
///
/// Field order is load-bearing: `Drop::drop` restores the globals first, then
/// the fields drop in declaration order — the pin mutex, then the env guard —
/// so the restore runs while BOTH locks are still held.
///
/// NEVER compiled into a release binary.
#[cfg(test)]
pub(crate) struct PlanCaptureLevelPin(
    std::sync::MutexGuard<'static, ()>,
    crate::test_env::EnvLockGuard,
);

#[cfg(test)]
impl PlanCaptureLevelPin {
    /// Pin the level to `level` AS AN AUTHORITATIVE ANSWER — a pinned level
    /// stands in for a poll that returned it, so the write paths see it as
    /// answered. Callable repeatedly under one guard for a test that sweeps
    /// several levels.
    pub(crate) fn set(&self, level: &str) {
        set_plan_capture_level(level);
        set_plan_capture_answered(true);
    }

    /// Put the process back in the "coord has not answered yet" state (the
    /// level is left as it is) — the cold-start window.
    pub(crate) fn set_unanswered(&self) {
        set_plan_capture_answered(false);
    }

    /// Pin the cached `resolved_scope` beside the level.
    pub(crate) fn set_scope(&self, scope: Option<&str>) {
        set_plan_capture_scope(scope.map(str::to_string));
    }

    /// Plant one document in the process-global briefing cache.
    pub(crate) fn set_briefing(&self, name: &str, doc: BriefingDocument) {
        if let Ok(mut g) = briefing_cache().write() {
            g.insert(name.to_string(), doc);
        }
    }
}

#[cfg(test)]
impl Drop for PlanCaptureLevelPin {
    fn drop(&mut self) {
        set_plan_capture_level(PLAN_CAPTURE_DEFAULT_LEVEL);
        set_plan_capture_answered(false);
        set_plan_capture_scope(None);
        clear_briefing_cache();
        // The list validator is process-global too, and a test that plants one
        // and then fails an assertion would otherwise leak it into the next.
        set_briefing_list_etag(None);
    }
}

/// Reset the briefing cache to its fail-safe value: EMPTY, i.e. every render
/// falls back to the compiled-in builtin.
#[cfg(test)]
fn clear_briefing_cache() {
    if let Ok(mut g) = briefing_cache().write() {
        g.clear();
    }
}

/// Build a [`BriefingDocument`] for a test without spelling every field at each
/// call site.
#[cfg(test)]
pub(crate) fn briefing_for_test(
    body: &str,
    version: i64,
    provenance: BriefingProvenance,
) -> BriefingDocument {
    BriefingDocument {
        body: body.to_string(),
        version,
        fetched_at: "2026-08-20T00:00:00+00:00".to_string(),
        provenance,
    }
}

/// Acquire the pin. Blocks until any other pinning test has released it, and
/// restores the domain-default level AND the empty briefing cache when the returned
/// guard drops.
#[cfg(test)]
pub(crate) fn pin_plan_capture_level_for_test(level: &str) -> PlanCaptureLevelPin {
    static LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
    // The hierarchy root FIRST — see [`PlanCaptureLevelPin`]. Taking the pin's
    // own mutex before this is the AB/BA deadlock this line exists to prevent.
    let env = crate::test_env::env_lock();
    let guard = LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        // A poisoned mutex means a PREVIOUS test panicked while holding it. Its
        // `Drop` already restored the level, so the data is fine and blocking
        // every later test on it would only hide the original failure.
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let pin = PlanCaptureLevelPin(guard, env);
    pin.set(level);
    pin
}

/// Normalize coord's `effective_level` onto this domain's TWO levels. PURE.
///
/// Exactly `record` (case-insensitively, trimmed) turns capture on. Absent,
/// null, empty, and every unrecognised value — including the interception
/// domain's `observe` / `gate`, which mean nothing here — collapse to
/// [`PLAN_CAPTURE_UNRECOGNISED_LEVEL`] (`off`), NOT to the domain default:
/// never honor a level we cannot identify as an authorization to instruct.
/// (The no-row case, where the default does apply, is decided before this is
/// called — see [`plan_capture_outcome_for_body`].)
fn normalize_plan_capture_level(raw: Option<&str>) -> String {
    let level = raw
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if level == PLAN_CAPTURE_RECORD {
        PLAN_CAPTURE_RECORD.to_string()
    } else {
        PLAN_CAPTURE_UNRECOGNISED_LEVEL.to_string()
    }
}

/// The WRITE, if any, that `outcome` implies for the plan-capture cache. PURE —
/// this is the fail-safe contract itself, factored out of the loop so it is
/// directly testable rather than asserted about a re-implementation of the
/// loop's `match`.
///
/// `None` means **do not write at all**, which is stronger than writing the
/// last-good value back: "last-good is kept" then holds because no write
/// happened, not because a read-then-write round trip happened to compute the
/// same string. That also keeps this domain byte-identical in behaviour to the
/// two siblings, whose `Skipped`/`Kept` arms take no write lock either.
fn next_plan_capture_level(outcome: &PollOutcome) -> Option<String> {
    match outcome {
        PollOutcome::Updated(level) => Some(level.clone()),
        // An AUTHORITATIVE no-row answer ⇒ the domain default, `record` (D3 of
        // plan 2026-09-03-…-on-by-default). Coord already answers `record` on
        // that arm, so today this is belt-and-braces; it is what keeps the
        // runner correct if coord's resolver default is ever changed back.
        PollOutcome::UpdatedNoRow => Some(PLAN_CAPTURE_RECORD.to_string()),
        // Never produced for THIS domain — `plan_capture_outcome_for_error`
        // classifies every 401/404 as `Kept`. Should one arrive anyway it
        // carries no tenant answer, so it writes nothing: an explicit `off`
        // must not be flipped back to `record` by a status code.
        PollOutcome::ResetOff(_) => None,
        // Unpaired or a transient failure ⇒ the cache is left exactly as it was.
        PollOutcome::SkippedNoJwt | PollOutcome::Kept(_) => None,
    }
}

/// The edge-trigger KEY for a plan-capture outcome — what has to change before
/// another log line is emitted. PURE.
///
/// Not the outcome itself: [`PollOutcome::Kept`] carries the formatted reqwest
/// error, and a message that varies tick to tick (a DNS detail, an `os error N`
/// variant, an ephemeral port) is a *different value* every 45s, which would
/// turn "logged ONCE on a transition" into a line per tick under exactly the
/// sustained-failure conditions the once-per-transition rule exists for. So a
/// repeated failure collapses to one key, while a changed LEVEL or a changed
/// STATUS — the two things an operator needs to see — still open a new one.
fn plan_capture_log_key(outcome: &PollOutcome) -> String {
    match outcome {
        PollOutcome::Updated(level) => format!("updated:{level}"),
        PollOutcome::UpdatedNoRow => "updated:no-row".to_string(),
        PollOutcome::ResetOff(status) => format!("reset:{status}"),
        PollOutcome::SkippedNoJwt => "skipped".to_string(),
        PollOutcome::Kept(_) => "kept".to_string(),
    }
}

// ===========================================================================
// Process-global cache #5 — the tenant-wide account-selection mode
// ===========================================================================
//
// Numbered #5 though it sits here: it is the third LEVEL-carrying domain and
// belongs beside the plan-capture level it mirrors, while #4 (the briefings)
// kept its number when this cache was added.

/// The cached fleet account-selection mode. `None` = the fleet has NO opinion
/// (the resting and fail-safe value) — never a made-up default mode, because a
/// default mode here would be FORCE-APPLIED over every unpinned machine's local
/// choice.
static ACCOUNT_SELECTION_MODE: OnceLock<RwLock<Option<AccountSelectionMode>>> = OnceLock::new();

/// The cache's INITIAL value, as a named function so a test can assert the
/// shipping expression (see [`new_plan_capture_cache`]).
fn new_account_selection_cache() -> RwLock<Option<AccountSelectionMode>> {
    RwLock::new(None)
}

fn account_selection_cache() -> &'static RwLock<Option<AccountSelectionMode>> {
    ACCOUNT_SELECTION_MODE.get_or_init(new_account_selection_cache)
}

/// The fleet's account-selection mode, `None` when the fleet has no opinion
/// (before the first successful poll, after an auth/absent reset, on a no-row
/// or unrecognised answer, and on a poisoned lock).
///
/// SYNCHRONOUS + lock-only — read on the spawn path by
/// [`crate::claude_accounts::effective_selection_mode`] /
/// [`crate::claude_accounts::resolve_for_cli_settings`], which must not do
/// network I/O. This is the fleet's HALF of the decision only; the pin and the
/// local mode are combined with it by
/// [`crate::claude_accounts::resolve_selection_mode`].
pub(crate) fn fleet_account_selection_mode() -> Option<AccountSelectionMode> {
    account_selection_cache().read().ok().and_then(|g| *g)
}

/// Whether coord has ANSWERED the account-selection domain at least once in
/// this process (a 2xx row / no-row answer, or an auth/absent reset). Until
/// then the cache's `None` means "not yet asked", not "the fleet has no
/// opinion", so a REPORT of the selection's source (the env capture) must say
/// `unknown` rather than `local`. Never reset. Decision sites ignore it — they
/// fail safe to the local mode either way.
static ACCOUNT_SELECTION_ANSWERED: AtomicBool = AtomicBool::new(false);

/// See [`ACCOUNT_SELECTION_ANSWERED`]. Lock-free, safe on any path.
pub(crate) fn account_selection_answered() -> bool {
    ACCOUNT_SELECTION_ANSWERED.load(Ordering::Acquire)
}

/// Whether `outcome` is an answer from coord about the account-selection
/// domain. PURE. A skip while unpaired and a kept transient failure are not.
fn is_account_selection_answer(outcome: &PollOutcome) -> bool {
    matches!(
        outcome,
        PollOutcome::Updated(_) | PollOutcome::UpdatedNoRow | PollOutcome::ResetOff(_)
    )
}

/// Overwrite the cached fleet account-selection mode. Internal — only the poll
/// loop calls this (and the test guard below).
fn set_account_selection_mode(mode: Option<AccountSelectionMode>) {
    if let Ok(mut g) = account_selection_cache().write() {
        *g = mode;
    }
}

/// Test-only RAII pin over the fleet account-selection cache. Same two jobs as
/// [`PlanCaptureLevelPin`] — it SERIALIZES every test that pins the cache
/// (whichever module it lives in) and RESTORES `None` on `Drop`, so a failing
/// assertion cannot leak a fleet mode into the next test's account decision.
///
/// A mutex of its own rather than the plan-capture one: the two caches are read
/// by disjoint code (the spawn-time briefing vs. the account picker), so
/// sharing a lock would only serialize unrelated tests.
///
/// **It sits UNDER `env_lock` in the test-lock hierarchy**, exactly like
/// [`PlanCaptureLevelPin`]: it is acquired through
/// [`crate::test_env::hierarchy_lock`], which takes `env_lock` FIRST and holds
/// it for the pin's life. `env_lock` is reentrant per thread, so a test may
/// take this pin and `env_lock` / `isolated_ambient()` / the plan-capture pin
/// in EITHER order without an AB/BA cycle. `env_test_lock_hierarchy_guard.rs`
/// enforces the shape.
///
/// Field order is load-bearing: `Drop::drop` restores the cache first, then the
/// [`crate::test_env::TestLockGuard`] releases the pin mutex and then the env
/// lock — so the restore runs while BOTH locks are still held.
///
/// NEVER compiled into a release binary.
#[cfg(test)]
pub(crate) struct AccountSelectionPin(crate::test_env::TestLockGuard);

#[cfg(test)]
impl AccountSelectionPin {
    /// Pin the fleet mode to `mode`. Callable repeatedly under one guard.
    pub(crate) fn set(&self, mode: Option<AccountSelectionMode>) {
        set_account_selection_mode(mode);
    }
}

#[cfg(test)]
impl Drop for AccountSelectionPin {
    fn drop(&mut self) {
        set_account_selection_mode(None);
    }
}

/// Acquire the pin with the fleet mode set to `mode`. Blocks until any other
/// pinning test has released it; restores "no fleet opinion" on drop.
#[cfg(test)]
pub(crate) fn pin_account_selection_for_test(
    mode: Option<AccountSelectionMode>,
) -> AccountSelectionPin {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // The hierarchy root (`env_lock`) FIRST, then this pin's own mutex — see
    // [`AccountSelectionPin`]. Poison-recovering: a previous pinning test that
    // panicked already restored `None` in its `Drop`, so the data is fine.
    let pin = AccountSelectionPin(crate::test_env::hierarchy_lock(&LOCK));
    pin.set(mode);
    pin
}

/// The guards a test holds when it reaches account selection through a
/// production path that reads the machine roster (the config report, the
/// retry loop's rate-limit rotation): an isolated ambient, THEN the fleet pin
/// at "no fleet opinion".
///
/// Both guards are children of `env_lock` (the ambient holds it directly, the
/// fleet pin through [`crate::test_env::hierarchy_lock`]), and `env_lock` is
/// reentrant per thread, so the pair cannot deadlock against any other test
/// whatever order that test takes them in. The ambient points
/// `QONTINUI_CONFIG_DIR` / `HOME` at an empty temp dir, so the per-instance
/// roster is empty. The machine-global roster is NOT reliably isolated: it
/// resolves through `dirs::config_dir()`, which is empty only on Linux under
/// the fixture with `XDG_CONFIG_HOME` unset or pointed at cargo-guard's
/// per-run sandbox. On Windows (`dirs` ignores HOME/USERPROFILE) or with an
/// exported `XDG_CONFIG_HOME` under raw cargo, the REAL roster may be read — so
/// a test that can reach a `RESOLVED_CONFIG_DIR` writer must also hold
/// `ai_provider::config::ResolvedConfigDirRestore`. The pin serializes the
/// holder against every other fleet-pin holder, including the test that
/// publishes a temp dir into `RESOLVED_CONFIG_DIR`.
///
/// Returned as a tuple whose fields drop in declaration order — the fleet pin
/// FIRST, then the ambient: the REVERSE of acquisition, which `EnvLockGuard`
/// requires. The ambient took `env_lock` first, so its guard owns the real
/// mutex; dropping it before the pin would release `env_lock` while the pin's
/// nested guard still counted as held — a silent loss of exclusion over the
/// pin's restore.
#[cfg(test)]
pub(crate) fn isolated_ambient_with_fleet_pin() -> (
    AccountSelectionPin,
    qontinui_runner_lib::ambient::test_support::IsolatedAmbient,
) {
    let ambient = crate::test_env::isolated_ambient();
    let pin = pin_account_selection_for_test(None);
    (pin, ambient)
}

/// Normalize coord's `effective_level` onto an account-selection mode. PURE.
///
/// Trimmed, ASCII-case-insensitive match against the three
/// [`AccountSelectionMode::as_str`] spellings ⇒ `Some(mode)`. Absent, empty, a
/// typo, and coord's own no-row fallback `off` ⇒ `None`: a level this runner
/// cannot identify is "no fleet opinion", never a guessed mode — a guessed mode
/// would be force-applied over every unpinned machine.
fn normalize_account_selection_level(raw: Option<&str>) -> Option<AccountSelectionMode> {
    AccountSelectionMode::from_wire(raw?)
}

/// The WRITE, if any, that `outcome` implies for the account-selection cache.
/// PURE — the fail-safe contract itself, shaped like
/// [`next_plan_capture_level`].
///
/// - `None` ⇒ do not write at all (unpaired, or a transient failure: the
///   last-good value is kept because no write happened).
/// - `Some(None)` ⇒ write "no fleet opinion" (an absent/auth reset, or an
///   authoritative no-row answer).
/// - `Some(Some(mode))` ⇒ the fleet names a mode.
fn next_account_selection(outcome: &PollOutcome) -> Option<Option<AccountSelectionMode>> {
    match outcome {
        PollOutcome::Updated(level) => Some(normalize_account_selection_level(Some(level))),
        PollOutcome::UpdatedNoRow | PollOutcome::ResetOff(_) => Some(None),
        PollOutcome::SkippedNoJwt | PollOutcome::Kept(_) => None,
    }
}

/// Render a fleet account-selection value for a log line or the config report.
fn describe_account_selection(mode: Option<AccountSelectionMode>) -> &'static str {
    mode.map_or("(no fleet opinion — local mode governs)", |m| m.as_str())
}

// ===========================================================================
// Process-global cache #6 — the tenant-wide permission auto-accept dial
// ===========================================================================
//
// Plan `2026-10-23-runner-sessions-stop-at-permission-dialogs-so-accept-them-by-default-with-a-tenant-switch`
// D1. Read by [`crate::session::permission_accept`], which decides — live, per
// `PermissionRequest` — whether the runner's pad answers a session's dialog.
//
// The posture is plan capture's ANSWERED gate, and deliberately NOT its no-row
// default: only a level coord has ANSWERED in this process is acted on, and the
// level is whatever coord's `effective_level` says on every 2xx — the no-row
// answer included. Coord owns this domain's default (`domain_default_level`
// answers `on` for a tenant with no row, plan Phase 1); the runner keeps no
// default of its own for it. A coord that predates that Phase answers a no-row
// `off`, and the runner then stays off — the fail-closed direction for a dial
// that decides who answers a permission prompt. Concretely:
//
// - Before the FIRST 2xx in this process ⇒ UNANSWERED ⇒ nothing is accepted.
// - A 2xx ⇒ answered, level = coord's `effective_level`, normalized onto
//   `on` | `off`; anything else is UNRECOGNISED and is not `on`.
// - A **401 / 404** keeps the last-good level and does not mark an answer (the
//   plan-capture reasoning: neither is a statement about the tenant's policy).
// - A network / decode error keeps last-good. Unpaired ⇒ skipped quietly.
// - A poisoned lock reads as UNRECOGNISED — never `on`.
//
// The `resolved_scope` of each 2xx is cached beside the level, because the two
// consumers read the SAME level with different bars. The interactive verdict
// needs only an answered `on` (any scope — after coord's Phase 1 the no-row
// default IS `on`). The stream-json path refuses headless requests, so it acts
// only on an `off` the tenant CHOSE: an answered `off` whose scope is an
// explicit row (not `none`). A coord that predates Phase 1 answers this domain
// `off` with `resolved_scope: "none"` (the unknown-domain default) — a runner
// shipped first must not read that as "deny every headless tool request".

/// The fleet-policy domain carrying the permission auto-accept dial.
pub(crate) const PERMISSION_AUTO_ACCEPT_DOMAIN: &str = "permission_auto_accept";

/// The level that turns auto-accept ON. The ONE spelling the verdict compares
/// against ([`crate::session::permission_accept::permission_accept_verdict`]).
pub(crate) const PERMISSION_AUTO_ACCEPT_ON: &str = "on";

/// The level that turns auto-accept OFF — the only level the stream-json path
/// acts on (an answered `off` from an EXPLICIT row denies a headless control
/// request, D5; see [`PermissionAutoAcceptDial::resolved_scope`]).
pub(crate) const PERMISSION_AUTO_ACCEPT_OFF: &str = "off";

/// What an unrecognised level (and the cache before any answer, and a poisoned
/// lock) normalizes to: the empty string, which is neither `on` nor `off`.
const PERMISSION_AUTO_ACCEPT_UNRECOGNISED: &str = "";

/// Everything the dial holds, as ONE value behind ONE lock, so a reader can
/// never see the level of one poll beside the scope, answer time or tenant of
/// another.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PermissionAutoAcceptDial {
    /// Whether coord has given THIS process a 2xx answer at least once. Never
    /// reset: later failures keep last-good. Freshness is
    /// [`Self::answered_at`]'s job, judged by the reader
    /// ([`crate::session::permission_accept`]).
    pub(crate) answered: bool,
    /// `on` | `off` | [`PERMISSION_AUTO_ACCEPT_UNRECOGNISED`].
    pub(crate) level: String,
    /// The `resolved_scope` of the last 2xx (`none` = no row, coord's domain
    /// default applied; `tenant` / `repo` / … = an explicit row), or `None`
    /// before any answer and on a coord that sends no scope.
    pub(crate) resolved_scope: Option<String>,
    /// When the last 2xx arrived. An answer that is not refreshed — the device
    /// credential went dark and every poll since has 401'd — goes STALE, and
    /// the interactive verdict reads a stale answer as unanswered.
    pub(crate) answered_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The tenant whose credential the last 2xx was asked under (the `tenant`
    /// claim of the presented device JWT), or `None` when that credential names
    /// no tenant. The dial is the DEFAULT credential's tenant's dial, so a
    /// terminal spawned for a different tenant is not governed by it.
    pub(crate) tenant: Option<uuid::Uuid>,
}

static PERMISSION_AUTO_ACCEPT_STATE: OnceLock<RwLock<PermissionAutoAcceptDial>> = OnceLock::new();

fn permission_auto_accept_state() -> &'static RwLock<PermissionAutoAcceptDial> {
    PERMISSION_AUTO_ACCEPT_STATE.get_or_init(|| RwLock::new(PermissionAutoAcceptDial::default()))
}

/// The dial as it stands RIGHT NOW, in one read. A poisoned lock reads as the
/// cold-start value (unanswered) — never `on`. Lock-only, safe on the request
/// path — the pad and the stream-json dispatcher both read it once per
/// decision.
pub(crate) fn permission_auto_accept_dial() -> PermissionAutoAcceptDial {
    permission_auto_accept_state()
        .read()
        .map(|g| g.clone())
        .unwrap_or_default()
}

fn write_permission_auto_accept_state(f: impl FnOnce(&mut PermissionAutoAcceptDial)) {
    if let Ok(mut g) = permission_auto_accept_state().write() {
        f(&mut g);
    }
}

/// Normalize coord's `effective_level` onto `on` | `off`. PURE. Trimmed and
/// ASCII-case-insensitive; absent, empty and every other value normalize to
/// [`PERMISSION_AUTO_ACCEPT_UNRECOGNISED`] — a level this runner cannot
/// identify is never an authorization to answer a prompt.
fn normalize_permission_auto_accept_level(raw: Option<&str>) -> String {
    let level = raw
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if level == PERMISSION_AUTO_ACCEPT_ON || level == PERMISSION_AUTO_ACCEPT_OFF {
        level
    } else {
        PERMISSION_AUTO_ACCEPT_UNRECOGNISED.to_string()
    }
}

/// Classify a 2xx body. PURE. Always [`PollOutcome::Updated`] with coord's own
/// level — including the no-row answer (`resolved_scope: "none"`), whose level
/// is coord's domain default for this domain. See the section comment for why
/// the runner adds no default of its own here.
fn permission_auto_accept_outcome_for_body(body: &FleetPolicyResponse) -> PollOutcome {
    PollOutcome::Updated(normalize_permission_auto_accept_level(
        body.effective_level.as_deref(),
    ))
}

/// Map a fetch failure onto this domain's outcome. PURE. A **401** and a
/// **404** KEEP last-good (as [`plan_capture_outcome_for_error`] does, for the
/// same reasons): neither says anything about the tenant's policy, and a reset
/// would flip an explicit `off` the tenant chose.
fn permission_auto_accept_outcome_for_error(err: FetchError) -> PollOutcome {
    match err {
        FetchError::AuthOrAbsent(status) => PollOutcome::Kept(format!(
            "coord answered {status} — not a statement about the tenant's \
             {PERMISSION_AUTO_ACCEPT_DOMAIN} policy, keeping last-good"
        )),
        other => level_outcome_for_error(other),
    }
}

/// Whether `outcome` is an authoritative answer. PURE. Only a 2xx is.
fn is_authoritative_permission_auto_accept_answer(outcome: &PollOutcome) -> bool {
    matches!(outcome, PollOutcome::Updated(_) | PollOutcome::UpdatedNoRow)
}

/// The WRITE, if any, that `outcome` implies for the level. PURE.
/// `None` ⇒ no write at all (last-good kept because nothing was written).
fn next_permission_auto_accept_level(outcome: &PollOutcome) -> Option<String> {
    match outcome {
        PollOutcome::Updated(level) => Some(level.clone()),
        // Never produced for this domain (the body classifier always answers
        // `Updated`); an answer that carried no level is not `on`.
        PollOutcome::UpdatedNoRow => Some(PERMISSION_AUTO_ACCEPT_UNRECOGNISED.to_string()),
        PollOutcome::ResetOff(_) | PollOutcome::SkippedNoJwt | PollOutcome::Kept(_) => None,
    }
}

/// What one permission auto-accept poll yields: the cache outcome, the scope
/// coord reported beside it, and the tenant the presented credential names
/// (scope and tenant are `None` on any non-2xx).
#[derive(Debug, Clone, PartialEq, Eq)]
struct PermissionAutoAcceptPoll {
    outcome: PollOutcome,
    resolved_scope: Option<String>,
    tenant: Option<uuid::Uuid>,
}

/// Apply one poll to the dial, in ONE write: the level, and — only for an
/// authoritative answer — the scope, the answered flag, the answer time and
/// the answering tenant. A kept failure says nothing new about which row is in
/// force, so it moves none of them. The SAME function the poll loop calls, so
/// a test drives the shipping sequence rather than a copy of it.
fn apply_permission_auto_accept_poll(
    poll: &PermissionAutoAcceptPoll,
    now: chrono::DateTime<chrono::Utc>,
) {
    let level = next_permission_auto_accept_level(&poll.outcome);
    let authoritative = is_authoritative_permission_auto_accept_answer(&poll.outcome);
    write_permission_auto_accept_state(|s| {
        if let Some(level) = level {
            s.level = level;
        }
        if authoritative {
            s.answered = true;
            s.resolved_scope = poll.resolved_scope.clone();
            s.answered_at = Some(now);
            s.tenant = poll.tenant;
        }
    });
}

/// One poll of the [`PERMISSION_AUTO_ACCEPT_DOMAIN`] cache, under the DEFAULT
/// device credential — the same one every other domain here is asked under —
/// recording which tenant that credential names.
async fn poll_permission_auto_accept_once() -> PermissionAutoAcceptPoll {
    let device_jwt = match crate::auth::AuthManager::new().get_access_token() {
        Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => {
            return PermissionAutoAcceptPoll {
                outcome: permission_auto_accept_outcome_for_error(FetchError::NoJwt),
                resolved_scope: None,
                tenant: None,
            }
        }
    };
    let tenant = crate::auth::jwt_tenant_claim(&device_jwt);
    match fetch_fleet_policy_with(PERMISSION_AUTO_ACCEPT_DOMAIN, &device_jwt).await {
        Ok((body, _base)) => permission_auto_accept_poll_for_body(&body, tenant),
        Err(e) => PermissionAutoAcceptPoll {
            outcome: permission_auto_accept_outcome_for_error(e),
            resolved_scope: None,
            tenant: None,
        },
    }
}

/// A 2xx body → outcome + its trimmed `resolved_scope` + the answering tenant.
/// PURE.
fn permission_auto_accept_poll_for_body(
    body: &FleetPolicyResponse,
    tenant: Option<uuid::Uuid>,
) -> PermissionAutoAcceptPoll {
    PermissionAutoAcceptPoll {
        outcome: permission_auto_accept_outcome_for_body(body),
        resolved_scope: body
            .resolved_scope
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        tenant,
    }
}

/// Test-only RAII pin over the permission auto-accept dial. SERIALIZES every
/// test that reads or writes the dial (the pad, the stream-json dispatcher and
/// this module's own tests) and RESTORES "unanswered" on `Drop`, so a failing
/// assertion cannot leak an answered `on` into another test.
///
/// Sits UNDER `env_lock` in the test-lock hierarchy, exactly like
/// [`AccountSelectionPin`]: acquired through [`crate::test_env::hierarchy_lock`].
///
/// NEVER compiled into a release binary.
#[cfg(test)]
pub(crate) struct PermissionAutoAcceptPin(crate::test_env::TestLockGuard);

#[cfg(test)]
impl PermissionAutoAcceptPin {
    /// Pin the level AS A FRESH AUTHORITATIVE ANSWER from an EXPLICIT tenant
    /// row, asked under a credential that names no tenant.
    pub(crate) fn set(&self, level: &str) {
        self.set_with_scope(level, Some("tenant"));
    }

    /// Pin a fresh authoritative answer with an explicit `resolved_scope` —
    /// `Some("none")` is coord's no-row default, `None` a coord that sends no
    /// scope.
    pub(crate) fn set_with_scope(&self, level: &str, scope: Option<&str>) {
        self.set_dial(PermissionAutoAcceptDial {
            answered: true,
            level: level.to_string(),
            resolved_scope: scope.map(str::to_string),
            answered_at: Some(chrono::Utc::now()),
            tenant: None,
        });
    }

    /// Pin the whole dial.
    pub(crate) fn set_dial(&self, dial: PermissionAutoAcceptDial) {
        write_permission_auto_accept_state(|s| *s = dial);
    }

    /// Back to the cold-start state: no answer, no level, no scope.
    pub(crate) fn set_unanswered(&self) {
        self.set_dial(PermissionAutoAcceptDial::default());
    }

    /// Feed one poll through the shipping apply path: `Some(level)` is a 2xx
    /// from an explicit tenant row, `None` a transient failure.
    pub(crate) fn apply(&self, outcome_level: Option<&str>) {
        let poll = match outcome_level {
            Some(level) => PermissionAutoAcceptPoll {
                outcome: PollOutcome::Updated(normalize_permission_auto_accept_level(Some(level))),
                resolved_scope: Some("tenant".to_string()),
                tenant: None,
            },
            None => PermissionAutoAcceptPoll {
                outcome: PollOutcome::Kept("test: transient failure".to_string()),
                resolved_scope: None,
                tenant: None,
            },
        };
        apply_permission_auto_accept_poll(&poll, chrono::Utc::now());
    }
}

#[cfg(test)]
impl Drop for PermissionAutoAcceptPin {
    fn drop(&mut self) {
        write_permission_auto_accept_state(|s| *s = PermissionAutoAcceptDial::default());
    }
}

/// Acquire the pin in the cold-start (unanswered) state. Blocks until any
/// other pinning test has released it.
#[cfg(test)]
pub(crate) fn pin_permission_auto_accept_for_test() -> PermissionAutoAcceptPin {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let pin = PermissionAutoAcceptPin(crate::test_env::hierarchy_lock(&LOCK));
    pin.set_unanswered();
    pin
}

// ===========================================================================
// Process-global cache #4 — the operator-editable session-briefing documents
// ===========================================================================

/// Coord prompt-document KIND carrying the runner-injected session prompts
/// (plan `2026-08-20-runner-session-briefing-versioned-and-operator-editable`).
pub(crate) const BRIEFING_KIND: &str = "session_briefing";

/// The base briefing [`crate::terminal::runner_context`] renders.
pub(crate) const BRIEFING_RUNNER_SESSION: &str = "runner-session";

/// The fleet-gated plan-capture clause appended to the base briefing. It moves
/// with the briefing because an operator who can edit one but not the other
/// cannot see the whole prompt.
pub(crate) const BRIEFING_PLAN_CAPTURE_CLAUSE: &str = "plan-capture-clause";

/// The SECOND runner-injected prompt, rendered by [`crate::mcp::ai_session`] on
/// a spawn seam `runner_context` never reaches.
pub(crate) const BRIEFING_AI_SESSION_RULES: &str = "ai-session-rules";

/// The three fixed names this runner reads under [`BRIEFING_KIND`]. Extra rows
/// an operator creates under this kind are INERT — the names are constants on
/// both sides.
pub(crate) const BRIEFING_NAMES: [&str; 3] = [
    BRIEFING_RUNNER_SESSION,
    BRIEFING_PLAN_CAPTURE_CLAUSE,
    BRIEFING_AI_SESSION_RULES,
];

/// The on-disk last-good store, under the directory
/// [`crate::settings::resolve_config_dir`] names — see [`briefing_store_path`]
/// for why it is the non-creating resolver.
const BRIEFING_STORE_FILE: &str = "session-briefing.cache.json";

/// How far a cached body has travelled from coord.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BriefingProvenance {
    /// Fetched or re-confirmed (304) by a live poll in THIS process.
    Coord,
    /// Restored from [`BRIEFING_STORE_FILE`] and not yet re-confirmed — the
    /// runner may be offline, unpaired, or simply not have ticked yet.
    Cached,
}

/// A cached `session_briefing` document.
///
/// Serialized as-is into the disk store, so every field carries
/// `#[serde(default)]`: a store written by an older build must degrade to a
/// usable value rather than failing the whole restore.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct BriefingDocument {
    /// The RAW body as coord served it — placeholders unsubstituted and
    /// UNVALIDATED. The render-time guard
    /// ([`crate::mcp::session_briefing::validate_body`]) runs on the way OUT,
    /// not on the way in, so a body planted directly in the store file is
    /// refused at exactly the point where the prompt is built.
    #[serde(default)]
    pub(crate) body: String,
    /// The row's `current_version`, as it appears on the provenance line, and
    /// the value the per-tick version gate compares against — a body is only
    /// re-fetched when the LIST says this number moved.
    #[serde(default)]
    pub(crate) version: i64,
    /// When the body was last confirmed against coord (RFC 3339).
    #[serde(default)]
    pub(crate) fetched_at: String,
    #[serde(default = "default_briefing_provenance")]
    pub(crate) provenance: BriefingProvenance,
}

/// A restored store is `cached` by construction — the process has not yet
/// spoken to coord about it, and saying `coord` would be a claim the runner
/// cannot back.
fn default_briefing_provenance() -> BriefingProvenance {
    BriefingProvenance::Cached
}

type BriefingCache = std::collections::HashMap<String, BriefingDocument>;

static SESSION_BRIEFINGS: OnceLock<RwLock<BriefingCache>> = OnceLock::new();

fn briefing_cache() -> &'static RwLock<BriefingCache> {
    SESSION_BRIEFINGS.get_or_init(|| RwLock::new(initial_briefing_cache()))
}

/// The cache's INITIAL value: the persisted last-good, if any.
///
/// Loading in the `OnceLock` initializer rather than from an explicit boot call
/// is deliberate — it makes "loaded BEFORE the first session can spawn"
/// structural rather than dependent on where someone wired the call. The read
/// is one small file, once per process.
#[cfg(not(test))]
fn initial_briefing_cache() -> BriefingCache {
    load_persisted_briefings()
}

/// Test builds never touch the real config dir (the `helper_tasks` posture).
#[cfg(test)]
fn initial_briefing_cache() -> BriefingCache {
    BriefingCache::new()
}

/// Read one cached `session_briefing` document.
///
/// SYNCHRONOUS + lock-only, like [`effective_plan_capture_level`] — this is
/// called from [`crate::terminal::runner_context`] on the spawn path. A
/// poisoned lock, or an absent document, both yield `None`, which the renderer
/// turns into the compiled-in builtin.
pub(crate) fn cached_briefing(name: &str) -> Option<BriefingDocument> {
    briefing_cache()
        .read()
        .ok()
        .and_then(|g| g.get(name).cloned())
}

/// Every cached document, for persistence. (The visibility route does NOT
/// use this — it takes its text from `runner_context()` itself.)
fn briefing_snapshot() -> BriefingCache {
    briefing_cache()
        .read()
        .map(|g| g.clone())
        .unwrap_or_default()
}

// ===========================================================================
// Layer 10 of the config report — the dial, as it stands RIGHT NOW.
//
// Plan `2026-08-20-effective-config-provenance-and-env-generation` Phase 4.
// ===========================================================================

/// Version `0` is UNKNOWN, never a generation number.
///
/// It is what a coord list row carrying no `current_version` decodes to and
/// what a persisted cache entry written by a build predating the field carries.
/// The rule is stated in the version gate's own comment further down and is
/// enforced at every surface that reads a briefing version: this module's
/// [`dial_snapshot`] and gate, and `session_briefing::Provenance`, which turns
/// it into `(version unknown)` rather than the `[briefing: coord … v0]` that
/// gate's comment names as the claim the plan forbids.
///
/// It lives HERE because this module owns the store, the version field and the
/// gate — `session_briefing` already depends on this one, so the rule travels
/// in the direction the modules already point. It used to be spelled three
/// separate ways across the two (`!= 0`, `> 0`, and a private `known_version`),
/// which is one fact with three chances to drift.
pub(crate) fn known_version(version: i64) -> Option<i64> {
    (version != 0).then_some(version)
}

/// One cached `session_briefing` document, reduced to what a report may say.
///
/// The BODY is deliberately absent. It is operator-authored prose that lands
/// verbatim in a system prompt, it can be arbitrarily long, and none of it is
/// needed to answer "which generation of the briefing is this session getting?"
/// — which is `version` + `fetched_at` + `provenance`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BriefingDial {
    /// One of [`BRIEFING_NAMES`].
    pub(crate) name: &'static str,
    /// `false` ⇒ no cached document under this name, so the renderer falls back
    /// to the compiled-in builtin. That is a reading about the CACHE, not a
    /// statement that coord has no such document.
    pub(crate) present: bool,
    /// The row's `current_version` as the cache holds it. `None` when the cache
    /// holds no document under this name AND when it holds one whose version is
    /// `0` — the value a list row with no `current_version` and an older
    /// build's store entry both decode to, which the version gate below already
    /// refuses to read as a generation number.
    pub(crate) version: Option<i64>,
    /// **The cache's own last-refresh time** (RFC 3339), as coord confirmed it.
    /// This is the sub-fact caches 1-3 cannot supply — see
    /// [`FleetPolicyDial::caches_expose_refresh_time`].
    pub(crate) fetched_at: Option<String>,
    /// `coord` (confirmed by a live poll in this process) vs `cached` (restored
    /// from the on-disk last-good and not yet re-confirmed).
    pub(crate) provenance: Option<&'static str>,
}

/// Everything the fleet-policy dial currently holds, in one atomic-enough read.
///
/// # The freshness asymmetry this type exists to make visible
///
/// Four process-global caches sit behind ONE poll loop, and they do NOT agree
/// about what they can tell you:
///
/// - Caches 1-3 and 8 (interception mode, session floors, plan-capture level,
///   command-safety rewrite level) are a
///   bare `RwLock<T>`. They hold a VALUE and nothing else — no stamp, no
///   generation counter. So "when did this last change?" is genuinely
///   unanswerable from here, and [`caches_expose_refresh_time`](Self::caches_expose_refresh_time)
///   says `false` rather than letting a consumer substitute the read time. A
///   read time presented as a refresh time would make every reading look
///   perfectly fresh, which is the precise lie a time-varying layer's row
///   exists to prevent.
/// - Cache 4 (the session briefings) DOES carry `fetched_at` + `provenance`
///   per document, because it is persisted across restarts and a restored
///   last-good must be distinguishable from a live confirmation.
///
/// Reporting both halves under one honest shape is why this is a struct and
/// not four getters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FleetPolicyDial {
    /// [`POLL_INTERVAL`] in milliseconds — the upper bound on how stale any of
    /// these values can be while the loop is running.
    pub(crate) poll_interval_ms: u128,
    /// Cache 1 — the effective install-interception mode.
    pub(crate) install_intercept_mode: String,
    /// Cache 1's resting value. Equal to `install_intercept_mode` means EITHER
    /// "the fleet says off" OR "no poll has ever succeeded", and the two are
    /// indistinguishable from this cache — which is itself worth reporting.
    pub(crate) install_intercept_default: &'static str,
    /// Cache 2 — the host lane's warn floor, in bytes. `None` = the fleet has
    /// no opinion (never `0`, which would disable the guard it names).
    pub(crate) host_warn_free_bytes: Option<u64>,
    /// Cache 2 — the host lane's critical floor, in bytes.
    pub(crate) host_critical_free_bytes: Option<u64>,
    /// Cache 2 — the WSL lane's warn floor, in bytes. NEVER interchangeable
    /// with the host lane's.
    pub(crate) wsl_warn_free_bytes: Option<u64>,
    /// Cache 2 — the WSL lane's critical floor, in bytes.
    pub(crate) wsl_critical_free_bytes: Option<u64>,
    /// Cache 2 — the thread lane's warn CEILING, in OS threads. `None` = the
    /// fleet has no opinion, which today is the ONLY value it can hold: no
    /// coord column publishes a thread ceiling yet (see
    /// [`SessionFloors::warn_thread_count`]). Reported anyway, because a dial
    /// that silently omits a cached term cannot be used to tell "the fleet said
    /// nothing" from "the runner never looked".
    pub(crate) threads_warn_count: Option<u32>,
    /// Cache 2 — the thread lane's critical CEILING, in OS threads.
    pub(crate) threads_critical_count: Option<u32>,
    /// Cache 3 — the plan-capture level (`off` | `record`).
    pub(crate) plan_capture_level: String,
    /// Cache 3's resting value — the domain default (`record`), what the level
    /// reads when the tenant has said nothing.
    pub(crate) plan_capture_default: &'static str,
    /// Cache 3's ON word, so a reader can tell whether the level is armed
    /// without knowing the vocabulary.
    pub(crate) plan_capture_record_level: &'static str,
    /// Whether coord has answered this process's plan-capture poll. `false`
    /// means the level is the unconfirmed default and the write paths are
    /// held — so a never-answered runner is distinguishable from an armed one.
    pub(crate) plan_capture_answered: bool,
    /// Cache 5 — the fleet's account-selection mode as its wire spelling, or
    /// `None` when the fleet has NO opinion (the resting value: the local mode
    /// governs). Not a string with a resting default like caches 1 and 3,
    /// because "no opinion" is not a mode and must not render as one.
    pub(crate) account_selection_mode: Option<&'static str>,
    /// Cache 8 — the RESOLVED `command_safety_rewrite` level (`on` | `off` |
    /// `unrecognised`; only `off` removes the carrier's `PreToolUse` guard).
    pub(crate) command_safety_rewrite_level: &'static str,
    /// Cache 8's resting value — the domain default (`on`).
    pub(crate) command_safety_rewrite_default: &'static str,
    /// Whether the guard is registered in carriers materialized now.
    pub(crate) command_safety_rewrite_guard_active: bool,
    /// Whether coord has answered this process's `command_safety_rewrite` poll.
    /// `false` ⇒ the level is the last answer persisted before a restart, or
    /// the default.
    pub(crate) command_safety_rewrite_answered: bool,
    /// Cache 4 — one entry per name in [`BRIEFING_NAMES`], always all three
    /// (an absent document is `present: false`, never a missing entry).
    pub(crate) briefings: Vec<BriefingDial>,
    /// `false`, always, for caches 1-3, 5 and 8 — see the type docs. Kept as a FIELD
    /// rather than a comment so the consumer's honesty is data-driven: a future
    /// stamp on those caches flips this and the report gains the fact without
    /// the consumer inventing one in the meantime.
    pub(crate) caches_expose_refresh_time: bool,
}

/// Snapshot every cache this poller owns, WITHOUT polling.
///
/// Lock-only and side-effect-free, exactly like the four production readers —
/// a config report must never be what makes a dial move, or the act of
/// observing changes the answer.
///
/// Not atomic across the four locks, and deliberately not made so: the poll
/// loop writes them within microseconds of each other once per
/// [`POLL_INTERVAL`], and taking a cross-cache lock here would put the config
/// report on the spawn path's critical section to buy a guarantee no reader of
/// the report can use.
pub(crate) fn dial_snapshot() -> FleetPolicyDial {
    use crate::fleet::resource_sample::Lane;

    let host = fleet_session_floors(Lane::Host.as_str());
    let wsl = fleet_session_floors(Lane::Wsl.as_str());
    let threads = fleet_session_floors(Lane::Threads.as_str());
    let cache = briefing_snapshot();
    let command_safety = command_safety::current();

    FleetPolicyDial {
        poll_interval_ms: POLL_INTERVAL.as_millis(),
        install_intercept_mode: effective_install_intercept_mode(),
        install_intercept_default: DEFAULT_MODE,
        host_warn_free_bytes: host.warn_free_bytes,
        host_critical_free_bytes: host.critical_free_bytes,
        wsl_warn_free_bytes: wsl.warn_free_bytes,
        wsl_critical_free_bytes: wsl.critical_free_bytes,
        threads_warn_count: threads.warn_thread_count,
        threads_critical_count: threads.critical_thread_count,
        plan_capture_level: effective_plan_capture_level(),
        plan_capture_default: PLAN_CAPTURE_DEFAULT_LEVEL,
        plan_capture_record_level: PLAN_CAPTURE_RECORD,
        plan_capture_answered: plan_capture_answered(),
        account_selection_mode: fleet_account_selection_mode().map(AccountSelectionMode::as_str),
        command_safety_rewrite_level: command_safety.level.as_str(),
        command_safety_rewrite_default: command_safety::DEFAULT.as_str(),
        command_safety_rewrite_guard_active: command_safety.level.guard_active(),
        command_safety_rewrite_answered: command_safety.answered,
        briefings: BRIEFING_NAMES
            .iter()
            .map(|name| match cache.get(*name) {
                Some(doc) => BriefingDial {
                    name,
                    present: true,
                    // `0` is UNKNOWN, not a generation — [`known_version`],
                    // the same rule the version gate below enforces. Reported
                    // verbatim it printed `runner-session=v0`, which made the
                    // report's own unknown-version arm unreachable and stated a
                    // version the runner does not have.
                    version: known_version(doc.version),
                    // Empty string is the serde default for a store written by
                    // a build that predates the field — report that as UNKNOWN
                    // rather than as an empty timestamp.
                    fetched_at: Some(doc.fetched_at.clone()).filter(|s| !s.is_empty()),
                    provenance: Some(match doc.provenance {
                        BriefingProvenance::Coord => "coord",
                        BriefingProvenance::Cached => "cached",
                    }),
                },
                None => BriefingDial {
                    name,
                    present: false,
                    version: None,
                    fetched_at: None,
                    provenance: None,
                },
            })
            .collect(),
        caches_expose_refresh_time: false,
    }
}

// ---- disk persistence (the `helper_tasks::store_path` posture) -------------

/// The last-good store path, resolved **without creating anything**.
///
/// [`crate::settings::resolve_config_dir`] honours `$QONTINUI_CONFIG_DIR`, which
/// the supervisor sets PER RUNNER INSTANCE. So "a restart does not revert the
/// tenant's edited briefing" is true per instance, and a freshly spawned
/// temp/secondary runner legitimately starts on the builtin until its first
/// poll. This is NOT machine-wide persistence, and `dirs::config_dir()` is
/// deliberately not used (`claude_accounts.rs:92-97` documents that as the
/// unscoped path).
///
/// # Why the NON-creating resolver, and why that matters here of all places
///
/// This function used to call `settings`' ensuring variant, whose doc says in
/// so many words *"Never call this from a read or a diagnostic"* — and this is
/// reached from a READ. [`briefing_cache`] initialises the `OnceLock` from
/// [`load_persisted_briefings`], so whichever caller touches the cache FIRST in
/// a process pays the resolution, and `config_report`'s layer 11 is one of them
/// (`config_report_cmd` → `dial_snapshot` → `briefing_snapshot` →
/// [`briefing_cache`]), as is its env-generation section by a second route
/// (`pty_child_command` → `terminal::runner_context` →
/// [`cached_briefing`]). Both run BEFORE the report stats the config directory,
/// so a runner launched with a typo'd `QONTINUI_CONFIG_DIR` had that directory
/// brought into existence by the report, which then printed `on disk: true` —
/// the report materializing the fault it was opened to explain. That is the
/// same defect `settings::resolve_config_dir`'s own F5 regression test closed
/// on layer 2, arriving through a third door.
///
/// Non-creation is the invariant, so the WRITER creates the directory
/// explicitly at its own call site ([`persist_briefings`]) rather than as a
/// side effect of asking where the file is.
fn briefing_store_path() -> Option<std::path::PathBuf> {
    crate::settings::resolve_config_dir()
        .ok()
        .map(|(dir, _config_dir_source)| dir.join(BRIEFING_STORE_FILE))
}

/// Restore the persisted last-good briefings. Best-effort: a missing file is
/// first boot, a corrupt file is logged and ignored. The decode rules live in
/// [`restore_briefings_from_str`].
#[cfg(not(test))]
fn load_persisted_briefings() -> BriefingCache {
    let Some(path) = briefing_store_path() else {
        return BriefingCache::new();
    };
    load_persisted_briefings_from(&path)
}

/// [`load_persisted_briefings`] against an EXPLICIT path.
///
/// Compiled in both cfgs, and the reason is the guard above: the `#[cfg(test)]`
/// twin of [`initial_briefing_cache`] means no test build ever reaches the real
/// store, so "the read path creates nothing" was a claim nothing could check.
/// Pointing this half at a root the test owns makes it checkable without
/// mutating `$QONTINUI_CONFIG_DIR` out from under every sibling test.
///
/// It READS ONLY. A missing file — and a missing parent DIRECTORY — are both
/// "first boot", never a reason to create either.
fn load_persisted_briefings_from(path: &std::path::Path) -> BriefingCache {
    let raw = match std::fs::read_to_string(path) {
        Ok(r) => r,
        Err(_) => return BriefingCache::new(), // first boot
    };
    let restored = restore_briefings_from_str(&raw);
    if !restored.is_empty() {
        info!(
            "session_briefing: restored {} persisted document(s) from {} \
             (labelled `cached` until the first poll confirms them)",
            restored.len(),
            path.display()
        );
    }
    restored
}

/// The PURE half of the restore: decode, drop unknown names, force-relabel.
///
/// Compiled in both cfgs so the interesting logic is testable — a test build
/// never reads the real config dir, but the rules below are exactly where a
/// planted or drifted store file would do damage.
///
/// Unknown document names are DROPPED: the three names are a closed contract,
/// and a store carrying a fourth is another build's or a planted file. Every
/// restored entry is marked [`BriefingProvenance::Cached`] regardless of what
/// the file claims, so a hand-edited `"provenance":"coord"` cannot buy a body a
/// label it has not earned in THIS process. A corrupt file is logged and
/// ignored — never a panic, never a partial restore.
fn restore_briefings_from_str(raw: &str) -> BriefingCache {
    match serde_json::from_str::<BriefingCache>(raw) {
        Ok(loaded) => loaded
            .into_iter()
            .filter(|(name, _)| BRIEFING_NAMES.contains(&name.as_str()))
            .map(|(name, mut doc)| {
                doc.provenance = BriefingProvenance::Cached;
                (name, doc)
            })
            .collect(),
        Err(e) => {
            warn!("session_briefing: persisted store unreadable — starting on builtin: {e}");
            BriefingCache::new()
        }
    }
}

/// Persist the current cache. Best-effort — a write failure only costs
/// durability across the next restart, never the in-memory state.
///
/// Called only when CONTENT changed, never on every 304: the store is up to
/// three 16 KiB bodies and rewriting it every 45s forever would be pure churn.
///
/// This is the ONLY place in this module allowed to create the config
/// directory, and it does so with an explicit `create_dir_all` rather than by
/// asking an ensuring resolver where the file lives — see
/// [`briefing_store_path`] for why that distinction is load-bearing.
/// `fs_atomic::atomic_write` writes its temp file into the parent, so the
/// parent has to exist first; a create failure is best-effort like every other
/// failure on this path.
#[cfg(not(test))]
fn persist_briefings() {
    let Some(path) = briefing_store_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            warn!("session_briefing: store dir create failed (best-effort): {e}");
            return;
        }
    }
    let snapshot = briefing_snapshot();
    let body = match serde_json::to_vec(&snapshot) {
        Ok(b) => b,
        Err(e) => {
            warn!("session_briefing: store serialize failed (best-effort): {e}");
            return;
        }
    };
    if let Err(e) = crate::fs_atomic::atomic_write(&path, &body) {
        warn!("session_briefing: store persist failed (best-effort): {e}");
    }
}

/// Test builds never touch the real config dir.
#[cfg(test)]
fn persist_briefings() {}

// ---- fetch + the fail-safe contract ---------------------------------------
//
// ## Why the conditional request is on the LIST route, not on each document
//
// The obvious shape — three conditional `GET
// /coord/agent-prompt-documents/session_briefing/<name>` with `If-None-Match`,
// for three 304s per tick — CANNOT WORK against coord as it stands. Only the
// LIST route implements the validator: coord's `get_agent_list` takes a
// `HeaderMap` and `list_response` compares `If-None-Match`, while
// `get_agent_one` takes no headers and `one_response` emits no `ETag`
// (`crates/coord/src/prompt_documents.rs`, verified on `origin/main`). A
// conditional single-document GET would therefore degrade SILENTLY to an
// unconditional body fetch — three full bodies every 45s forever, with the
// header doing nothing at all.
//
// So the tick is:
//
// 1. ONE conditional `GET …?kind=session_briefing`. Steady state is one 304.
// 2. On a 200, the list carries `current_version` per document but no bodies
//    (coord's `SUMMARY_COLS`). Fetch a body ONLY for a document whose version
//    actually moved.
//
// That is strictly fewer requests than the per-document form would have made
// even if it had worked, and it needs no coord change.

/// The agent-door LIST url, filtered to this kind. Coord scopes the rows to the
/// caller's tenant from the bearer — never pass a tenant here.
fn briefing_list_url(base: &str) -> String {
    format!(
        "{}/coord/agent-prompt-documents?kind={BRIEFING_KIND}",
        base.trim_end_matches('/')
    )
}

/// The agent-door SINGLE-document URL.
///
/// `/coord/agent-prompt-documents/*` is the DEVICE door. Its operator sibling
/// `/coord/prompt-documents/*` 403s a device JWT, which is why the render-time
/// guard also refuses a body that names it.
fn briefing_url(base: &str, name: &str) -> String {
    format!(
        "{}/coord/agent-prompt-documents/{BRIEFING_KIND}/{}",
        base.trim_end_matches('/'),
        urlencoding::encode(name)
    )
}

/// The LIST response's `ETag`, replayed as `If-None-Match`.
///
/// Process-global beside the document cache rather than a field on it: it
/// validates the SET of documents, not any one body, and pinning it to one
/// entry would make its lifetime depend on which document happened to be
/// cached.
static BRIEFING_LIST_ETAG: OnceLock<RwLock<Option<String>>> = OnceLock::new();

fn briefing_list_etag_cell() -> &'static RwLock<Option<String>> {
    BRIEFING_LIST_ETAG.get_or_init(|| RwLock::new(None))
}

fn briefing_list_etag() -> Option<String> {
    briefing_list_etag_cell()
        .read()
        .ok()
        .and_then(|g| g.clone())
}

fn set_briefing_list_etag(etag: Option<String>) {
    if let Ok(mut g) = briefing_list_etag_cell().write() {
        *g = etag;
    }
}

/// Outcome of the once-per-tick conditional LIST fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BriefingListOutcome {
    /// 2xx — `name → current_version` for every `session_briefing` row coord
    /// serves this device, plus the response validator.
    Updated {
        versions: std::collections::HashMap<String, i64>,
        etag: Option<String>,
    },
    /// 304 — the whole set is unchanged, so every cached body is CONFIRMED
    /// current (a cached body is only ever stored at a listed version).
    NotModified,
    /// No device JWT (unpaired) — skipped quietly, cache untouched.
    SkippedNoJwt,
    /// 401 / 403 / 404 — the kind is absent or this device is not authorized.
    /// Every cached body is DROPPED and the builtins render: never serve a
    /// guessed or another tenant's text.
    Reset(u16),
    /// Network / decode / other non-2xx — LAST-GOOD kept.
    Kept(String),
}

/// Why a single document's BODY fetch produced nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BodyFetchError {
    /// 401 / 403 / 404 for this one document.
    Absent(u16),
    /// Network / decode / other non-2xx.
    Failed(String),
}

/// The edge-trigger key for a list outcome, for the same reason
/// [`plan_capture_log_key`] exists: a formatted reqwest error varies tick to
/// tick and would defeat "logged ONCE, on a transition".
fn briefing_list_log_key(outcome: &BriefingListOutcome) -> String {
    match outcome {
        BriefingListOutcome::Updated { versions, .. } => {
            let mut names: Vec<String> =
                versions.iter().map(|(n, v)| format!("{n}=v{v}")).collect();
            names.sort();
            format!("list:{}", names.join(","))
        }
        BriefingListOutcome::NotModified => "list:not_modified".to_string(),
        BriefingListOutcome::SkippedNoJwt => "list:skipped".to_string(),
        BriefingListOutcome::Reset(status) => format!("list:reset:{status}"),
        BriefingListOutcome::Kept(_) => "list:kept".to_string(),
    }
}

/// Pull the summary array out of coord's list response — `documents: [...]`
/// (the served shape), tolerating a bare top-level array.
fn briefing_versions_from(value: &serde_json::Value) -> std::collections::HashMap<String, i64> {
    let rows = value
        .get("documents")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .or_else(|| value.as_array().cloned())
        .unwrap_or_default();
    rows.iter()
        .filter_map(|row| {
            let name = row.get("name").and_then(serde_json::Value::as_str)?.trim();
            // Only the three names this runner renders. Extra rows an operator
            // creates under this kind are INERT by construction.
            if !BRIEFING_NAMES.contains(&name) {
                return None;
            }
            let version = row
                .get("current_version")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or_default();
            Some((name.to_string(), version))
        })
        .collect()
}

/// Pull one document's body + version out of coord's row envelope
/// (`{document: {…}}` or flat) — the `continuation_verdict::rules_from_doc_body`
/// posture.
fn briefing_body_from(value: &serde_json::Value) -> Option<(String, i64)> {
    let doc = value.get("document").unwrap_or(value);
    let body = doc.get("body").and_then(serde_json::Value::as_str)?;
    if body.trim().is_empty() {
        return None;
    }
    let version = doc
        .get("current_version")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or_default();
    Some((body.to_string(), version))
}

/// Does `status` mean "this document is absent, or not this device's to read"?
///
/// **403 and 404 only — deliberately NOT 401.** They are different claims:
///
/// - `403` / `404` are statements about the DOCUMENT. Dropping the cached body
///   is right: never keep serving text this tenant no longer has.
/// - `401` is a statement about the CREDENTIAL. Device JWTs live ~4h and
///   [`crate::coord_http::have_device_token`] only checks that a bearer
///   EXISTS, not that it is still valid — so an expired-but-present token
///   produces a 401 on a perfectly healthy tenant. Folding that into the reset
///   arm would drop every cached body, mark the cache changed, and rewrite the
///   on-disk store EMPTY: a token blip would permanently delete the tenant's
///   edited briefing. It is classified as a transient failure instead, which
///   keeps last-good.
fn is_absent_or_forbidden(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::NOT_FOUND
}

/// Is this the stale-credential status? Kept separate from
/// [`is_absent_or_forbidden`] so the distinction above is visible at both call
/// sites rather than implied by an omission.
fn is_stale_credential(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::UNAUTHORIZED
}

/// The ONE conditional LIST fetch per tick, through the mandated shared coord
/// seam ([`crate::coord_http::coord_client`] + [`crate::coord_http::coord_get`]).
///
/// A per-request timeout is set here because the shared client deliberately
/// carries no global one.
async fn fetch_briefing_list() -> BriefingListOutcome {
    if !crate::coord_http::have_device_token() {
        return BriefingListOutcome::SkippedNoJwt;
    }
    let Some(client) = crate::coord_http::coord_client() else {
        return BriefingListOutcome::Kept("shared coord client unavailable".to_string());
    };

    let (base, _coord_base_source) = qontinui_runner_lib::profiles::coord_base_with_source();
    let mut req = crate::coord_http::coord_get(client, briefing_list_url(&base))
        .timeout(Duration::from_secs(10));
    if let Some(etag) = briefing_list_etag() {
        req = req.header(reqwest::header::IF_NONE_MATCH, etag);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        // Full `source()` chain: this string is what the `Kept(err)` WARN below
        // renders, so a bare `{e}` made every transport fault read as the same
        // opaque `reqwest` line.
        Err(e) => {
            crate::util::egress_context::record_failure(
                crate::util::egress_context::EgressClient::FleetPolicyPoller,
            );
            return BriefingListOutcome::Kept(format!(
                "request: {}",
                crate::util::error_chain::error_chain(&e)
            ));
        }
    };

    let status = resp.status();
    if status == reqwest::StatusCode::NOT_MODIFIED {
        return BriefingListOutcome::NotModified;
    }
    if is_stale_credential(status) {
        return BriefingListOutcome::Kept("coord rejected the device token (401)".to_string());
    }
    if is_absent_or_forbidden(status) {
        return BriefingListOutcome::Reset(status.as_u16());
    }
    if !status.is_success() {
        return BriefingListOutcome::Kept(format!("coord status {}", status.as_u16()));
    }

    let etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    match resp.json::<serde_json::Value>().await {
        Ok(v) => BriefingListOutcome::Updated {
            versions: briefing_versions_from(&v),
            etag,
        },
        Err(e) => BriefingListOutcome::Kept(format!("decode: {e}")),
    }
}

/// Fetch ONE document's body. Unconditional by construction — coord's
/// single-document route emits no `ETag`, so there is nothing to validate
/// against, and the version gate above is what keeps this call rare.
async fn fetch_briefing_body(name: &str) -> Result<(String, i64), BodyFetchError> {
    let Some(client) = crate::coord_http::coord_client() else {
        return Err(BodyFetchError::Failed(
            "shared coord client unavailable".to_string(),
        ));
    };
    let (base, _coord_base_source) = qontinui_runner_lib::profiles::coord_base_with_source();
    let resp = crate::coord_http::coord_get(client, briefing_url(&base, name))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| {
            crate::util::egress_context::record_failure(
                crate::util::egress_context::EgressClient::FleetPolicyPoller,
            );
            BodyFetchError::Failed(format!(
                "request: {}",
                crate::util::error_chain::error_chain(&e)
            ))
        })?;

    let status = resp.status();
    if is_stale_credential(status) {
        return Err(BodyFetchError::Failed(
            "coord rejected the device token (401)".to_string(),
        ));
    }
    if is_absent_or_forbidden(status) {
        return Err(BodyFetchError::Absent(status.as_u16()));
    }
    if !status.is_success() {
        return Err(BodyFetchError::Failed(format!(
            "coord status {}",
            status.as_u16()
        )));
    }
    let value: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| BodyFetchError::Failed(format!("decode: {e}")))?;

    // A 2xx carrying no usable body is a MALFORMED answer, not a statement that
    // the document is absent — so it keeps last-good rather than resetting to
    // the builtin.
    briefing_body_from(&value)
        .ok_or_else(|| BodyFetchError::Failed("coord 2xx carried no document body".to_string()))
}

// ---- cache effects (each returns "the persisted content changed") ----------

/// Store a freshly fetched body. Always a content change worth persisting.
fn store_briefing(name: &str, body: String, version: i64) {
    if let Ok(mut g) = briefing_cache().write() {
        g.insert(
            name.to_string(),
            BriefingDocument {
                body,
                version,
                fetched_at: chrono::Utc::now().to_rfc3339(),
                provenance: BriefingProvenance::Coord,
            },
        );
    }
}

/// Drop one cached body — coord says the document is absent or this device may
/// not read it, so the compiled-in builtin renders.
fn drop_briefing(name: &str) -> bool {
    briefing_cache()
        .write()
        .map(|mut g| g.remove(name).is_some())
        .unwrap_or(false)
}

/// Mark one cached body as CONFIRMED against coord in this process: refresh its
/// stamp, and graduate a disk-restored entry from `cached` to `coord`. That
/// graduation is a persisted change; a plain re-confirmation is not.
fn confirm_briefing(name: &str) -> bool {
    let Ok(mut g) = briefing_cache().write() else {
        return false;
    };
    let Some(entry) = g.get_mut(name) else {
        return false;
    };
    entry.fetched_at = chrono::Utc::now().to_rfc3339();
    let promoted = entry.provenance == BriefingProvenance::Cached;
    entry.provenance = BriefingProvenance::Coord;
    promoted
}

/// A 304 on the list confirms every cached body at once.
fn confirm_all_briefings() -> bool {
    let mut changed = false;
    for name in BRIEFING_NAMES {
        changed |= confirm_briefing(name);
    }
    changed
}

/// The list validator to KEEP after a 200. PURE — this is the anti-wedge rule,
/// factored out of the loop so it is directly testable.
///
/// Storing the new etag while a body fetch is still outstanding wedges the
/// cache: the next tick would get a 304, which CONFIRMS what is cached rather
/// than retrying, and the document that failed would stay on the builtin until
/// somebody edited the list. So an unsettled tick keeps NO validator — the next
/// tick then pays one list body and retries. A 401/403/404 on a body is a
/// definitive answer and does not count as unsettled.
fn next_list_etag(every_body_settled: bool, etag: Option<&str>) -> Option<String> {
    if every_body_settled {
        etag.map(str::to_string)
    } else {
        None
    }
}

/// A 401/403/404 on the list drops every cached body at once.
fn clear_all_briefings() -> bool {
    let mut changed = false;
    for name in BRIEFING_NAMES {
        changed |= drop_briefing(name);
    }
    set_briefing_list_etag(None);
    changed
}

/// Poll the session-briefing documents once and apply the fail-safe contract,
/// logging each transition exactly once.
///
/// `last_logged` is keyed by document name (plus one `list:` key), because the
/// list and the three documents fail independently and a shared marker would
/// suppress one transition because another's had already been logged.
async fn poll_session_briefings_once(last_logged: &mut std::collections::HashMap<String, String>) {
    // Force the one-time disk restore HERE, off the spawn path, on every tick
    // including the ones that touch nothing else. Without this an unpaired or
    // offline runner never enters an arm that reads the cache, and the FIRST
    // `runner_context()` — which runs immediately before a PTY is opened — pays
    // the config-dir create plus the file read. The initializer is a `OnceLock`,
    // so every later call is free.
    let _ = cached_briefing(BRIEFING_RUNNER_SESSION);

    let list = fetch_briefing_list().await;
    let mut content_changed = false;

    match &list {
        // Unpaired, or a transient failure: the cache is left exactly as it
        // was, so the render keeps using the persisted last-good or the
        // builtin.
        BriefingListOutcome::SkippedNoJwt | BriefingListOutcome::Kept(_) => {}
        BriefingListOutcome::Reset(_) => {
            content_changed |= clear_all_briefings();
        }
        BriefingListOutcome::NotModified => {
            content_changed |= confirm_all_briefings();
        }
        BriefingListOutcome::Updated { versions, etag } => {
            // The new validator is stored only if EVERY body this list implied
            // was actually obtained. Storing it eagerly would wedge: a single
            // transient body-fetch failure would be followed by a 304 on the
            // next tick, which confirms the cache rather than retrying, and the
            // failed document would stay on the builtin until somebody edited
            // the list. Withholding the etag costs one extra list body per tick
            // until the retry succeeds, which is the right trade.
            let mut every_body_settled = true;
            for name in BRIEFING_NAMES {
                let Some(&listed) = versions.get(name) else {
                    // The row is not served to this device at all.
                    let dropped = drop_briefing(name);
                    content_changed |= dropped;
                    log_briefing_once(
                        last_logged,
                        name,
                        "absent",
                        format!(
                            "fleet_policy_poller: {BRIEFING_KIND}/{name} is not served to this \
                             device — rendering the compiled-in builtin"
                        ),
                        false,
                    );
                    continue;
                };

                // The version gate: a body is fetched ONLY when it moved.
                //
                // Version `0` is UNKNOWN on BOTH sides — it is what a list row
                // with no `current_version` decodes to and what a persisted
                // entry written by an older build carries — so `0 == 0` must
                // never read as "current". Letting it would promote a
                // disk-restored body from `cached` to `coord` and print
                // `[briefing: coord … v0]` for text this process never fetched,
                // which is exactly the claim the plan forbids.
                if known_version(listed)
                    .is_some_and(|v| cached_briefing(name).is_some_and(|d| d.version == v))
                {
                    content_changed |= confirm_briefing(name);
                    log_briefing_once(
                        last_logged,
                        name,
                        &format!("current:v{listed}"),
                        format!(
                            "fleet_policy_poller: {BRIEFING_KIND}/{name} is current at v{listed}"
                        ),
                        false,
                    );
                    continue;
                }

                match fetch_briefing_body(name).await {
                    Ok((body, body_version)) => {
                        // Prefer the body response's own version; fall back to
                        // the listed one when coord omitted it, so the version
                        // gate above cannot wedge on a perpetual 0.
                        let version = if body_version > 0 {
                            body_version
                        } else {
                            listed
                        };
                        store_briefing(name, body, version);
                        content_changed = true;
                        log_briefing_once(
                            last_logged,
                            name,
                            &format!("updated:v{version}"),
                            format!(
                                "fleet_policy_poller: {BRIEFING_KIND}/{name} updated to v{version} \
                                 (rendered on the next session spawn)"
                            ),
                            false,
                        );
                    }
                    Err(BodyFetchError::Absent(status)) => {
                        // A CONTRADICTION, not an answer: the list — same
                        // bearer, same tick — just served this row. Drop the
                        // body (fail-safe), but do NOT let the tick count as
                        // settled: keeping the validator would 304 the next
                        // tick, `confirm_all_briefings` would no-op on the
                        // absent name, and this document would sit on the
                        // builtin until somebody edited an unrelated row in the
                        // same kind.
                        every_body_settled = false;
                        content_changed |= drop_briefing(name);
                        log_briefing_once(
                            last_logged,
                            name,
                            &format!("reset:{status}"),
                            format!(
                                "fleet_policy_poller: coord returned {status} for the \
                                 {BRIEFING_KIND}/{name} body — dropping any cached body and \
                                 rendering the compiled-in builtin"
                            ),
                            false,
                        );
                    }
                    Err(BodyFetchError::Failed(e)) => {
                        every_body_settled = false;
                        log_briefing_once(
                            last_logged,
                            name,
                            "kept",
                            format!(
                                "fleet_policy_poller: {BRIEFING_KIND}/{name} body fetch failed \
                                 ({e}) — keeping the last-good body"
                            ),
                            true,
                        );
                    }
                }
            }
            set_briefing_list_etag(next_list_etag(every_body_settled, etag.as_deref()));
        }
    }

    // The list transition itself, on its own key.
    let list_key = briefing_list_log_key(&list);
    let (line, is_warn) = match &list {
        BriefingListOutcome::Updated { versions, .. } => (
            format!(
                "fleet_policy_poller: {BRIEFING_KIND} list refreshed ({} document(s) served)",
                versions.len()
            ),
            false,
        ),
        BriefingListOutcome::NotModified => (
            format!(
                "fleet_policy_poller: {BRIEFING_KIND} list unchanged (304) — cached bodies \
                 confirmed current"
            ),
            false,
        ),
        BriefingListOutcome::SkippedNoJwt => (
            format!(
                "fleet_policy_poller: no device JWT yet (unpaired) — skipping the \
                 {BRIEFING_KIND} list, briefings render from the persisted last-good or the \
                 compiled-in builtin"
            ),
            false,
        ),
        // 404 is the NORMAL answer until coord's half of the plan ships, so
        // this is info, not warn.
        BriefingListOutcome::Reset(status) => (
            format!(
                "fleet_policy_poller: coord returned {status} for the {BRIEFING_KIND} list \
                 (absent or unauthorized) — dropping any cached bodies and rendering the \
                 compiled-in builtins"
            ),
            false,
        ),
        BriefingListOutcome::Kept(e) => (
            format!(
                "fleet_policy_poller: {BRIEFING_KIND} list fetch failed ({e}) — keeping the \
                 last-good bodies"
            ),
            true,
        ),
    };
    log_briefing_once(last_logged, "list", &list_key, line, is_warn);

    if content_changed {
        persist_briefings();
    }
}

/// Emit `line` only when `key` differs from what was last logged for `slot`.
/// The edge-trigger behind "degradation is logged ONCE, on a transition".
fn log_briefing_once(
    last_logged: &mut std::collections::HashMap<String, String>,
    slot: &str,
    key: &str,
    line: String,
    is_warn: bool,
) {
    if last_logged.get(slot).map(String::as_str) == Some(key) {
        return;
    }
    last_logged.insert(slot.to_string(), key.to_string());
    if is_warn {
        warn!("{line}");
    } else {
        info!("{line}");
    }
}

// ===========================================================================
// Wire type (coord response subset)
// ===========================================================================

/// Subset of coord's `GET /coord/fleet-policy` response we read. `effective_level`
/// drives the level caches; `resolved_scope` decides the plan-capture domain's
/// no-row arm ([`plan_capture_outcome_for_body`]) and is cached for the
/// plan-library door's reads. `master_enabled` is NOT read — an earlier version
/// of this comment claimed it was "pulled through", and it never was. Every
/// field defaults so a coord that trims/renames a sibling field doesn't break
/// the decode.
#[derive(Debug, Clone, serde::Deserialize)]
struct FleetPolicyResponse {
    #[serde(default)]
    effective_level: Option<String>,
    /// Which scope's row produced `effective_level`: `none` when no row exists
    /// and coord's per-domain default applied, else the scope band it resolved
    /// at (`tenant`, `fleet`, …). Absent on a coord that predates the field.
    #[serde(default)]
    resolved_scope: Option<String>,
    /// On a no-row answer, WHICH default coord applied:
    /// `deployment_profile` (a self-hosted coord's egress `off`) or `product`.
    /// Absent on a coord that predates the egress family — which is exactly
    /// what [`crate::egress::classify_coord_answer`] needs to know, because
    /// such a coord's no-row answer for an `egress_*` domain is its generic
    /// unknown-domain default, not a tenant decision.
    #[serde(default)]
    default_source: Option<String>,
    /// Coord's own "I could not read the control columns" flag. `Some(false)`
    /// means the §D1 columns are not provisioned on that deployment yet, which
    /// is NOT the same statement as "the tenant set no floors". For the floors
    /// both produce the same, correct behaviour (no fleet term); for the
    /// workload-census switch they do not — an unreadable answer keeps an
    /// explicit tenant `off` ([`CensusSwitchAnswer::Unreadable`]).
    #[serde(default)]
    controls_available: Option<bool>,
    /// The §D1 controls object, `null` when coord cannot read the columns.
    #[serde(default)]
    controls: Option<ControlsPayload>,
    /// The capacity-model dial (D9), kept as coord served it for cache #7
    /// ([`capacity_model_from`]); `null` when coord could not read it, absent
    /// on a coord that predates it.
    #[serde(default)]
    capacity_model: Option<serde_json::Value>,
}

/// The subset of coord's `controls` object this poller reads: the four
/// session-protection byte floors from the plan's Part B item 1
/// (qontinui-web alembic revision `sess_guard_01`, coord's `CONTROL_COLS`
/// widening in its companion PR).
///
/// Deliberately NOT `#[serde(deny_unknown_fields)]` — coord's own
/// `FleetPolicyControls` denies unknown fields because it is a REQUEST type
/// where a typo'd control name must be rejected at the door; this is a RESPONSE
/// subset, where the six older §D1 controls (`min_free_mem_bytes_host`,
/// `sample_interval_secs`, …) and anything coord adds later must decode past us
/// untouched.
///
/// Every field is `Option<i64>` with a `#[serde(default)]`, which is what makes
/// the pre-migration wire — a `controls` object that carries the six older
/// fields and none of these four — decode cleanly to "no fleet opinion" rather
/// than to a decode error. `i64` rather than `u64` because the columns are
/// `BIGINT` and coord types them `Option<i64>`; the sign is dealt with in
/// [`floor_bytes`], not by a lossy cast.
#[derive(Debug, Clone, serde::Deserialize)]
struct ControlsPayload {
    #[serde(default)]
    min_free_bytes_sessions_host: Option<i64>,
    #[serde(default)]
    min_free_bytes_sessions_wsl: Option<i64>,
    #[serde(default)]
    min_free_bytes_sessions_critical_host: Option<i64>,
    #[serde(default)]
    min_free_bytes_sessions_critical_wsl: Option<i64>,
    /// Thread ceilings for the spawn gate's thread lane. **No coord column
    /// backs these yet** — they are named here so the term is plumbed end to
    /// end and starts working the day coord publishes it, which costs exactly
    /// the two `Option` fields below because this is a permissive response
    /// subset (see the type doc): today's payload carries neither key and both
    /// decode to `None`, which folds as "no fleet opinion".
    #[serde(default)]
    max_threads_sessions: Option<i64>,
    #[serde(default)]
    max_threads_sessions_critical: Option<i64>,
    /// The eight S7–S9 kernel/spawn thresholds (plan
    /// `2026-10-19-fleet-is-blind-to-kernel-object-leaks-and-os-process-creation-latency`
    /// D4, web revision `kernel_gauges_01`). The runner's local `osHealth`
    /// verdict grades against these so it and coord use one number; NULL or
    /// absent means the compiled default in `os_health::verdict` applies.
    #[serde(default)]
    kernel_token_objects_warn: Option<i64>,
    #[serde(default)]
    kernel_token_objects_breach: Option<i64>,
    #[serde(default)]
    kernel_token_slope_warn_per_hour: Option<i64>,
    #[serde(default)]
    kernel_pool_warn_bytes: Option<i64>,
    #[serde(default)]
    kernel_pool_breach_bytes: Option<i64>,
    #[serde(default)]
    kernel_nonpaged_warn_bytes: Option<i64>,
    #[serde(default)]
    spawn_p50_warn_ms: Option<i64>,
    #[serde(default)]
    spawn_p50_breach_ms: Option<i64>,
    /// The tenant's workload-census switch. Decoded leniently: a value that is
    /// not a JSON boolean is "no opinion" rather than a decode error, because a
    /// decode error here would cost this whole response — the session floors
    /// included. Coord's main does not serve this field yet: it arrives with
    /// the coord successor of qontinui-coord#3473. Until then it is absent,
    /// which is no opinion, so the census runs unless the local kill switch
    /// stops it.
    #[serde(default, deserialize_with = "lenient_bool")]
    workload_census_enabled: Option<bool>,
}

/// Fold a decoded response into the `osHealth` controls to cache. PURE.
///
/// Same fail-safe as [`session_floors_from`]: anything but a readable controls
/// object yields all-`None`, which grades against the compiled defaults —
/// coord's own defaults — rather than against nothing. A negative value is
/// dropped later, in `Thresholds::with_controls`.
fn os_health_controls_from(body: &FleetPolicyResponse) -> crate::os_health::OsHealthControls {
    if body.controls_available == Some(false) {
        return crate::os_health::OsHealthControls::default();
    }
    let Some(c) = body.controls.as_ref() else {
        return crate::os_health::OsHealthControls::default();
    };
    crate::os_health::OsHealthControls {
        kernel_token_objects_warn: c.kernel_token_objects_warn,
        kernel_token_objects_breach: c.kernel_token_objects_breach,
        kernel_token_slope_warn_per_hour: c.kernel_token_slope_warn_per_hour,
        kernel_pool_warn_bytes: c.kernel_pool_warn_bytes,
        kernel_pool_breach_bytes: c.kernel_pool_breach_bytes,
        kernel_nonpaged_warn_bytes: c.kernel_nonpaged_warn_bytes,
        spawn_p50_warn_ms: c.spawn_p50_warn_ms,
        spawn_p50_breach_ms: c.spawn_p50_breach_ms,
    }
}

/// `Some(b)` for a JSON boolean, `None` for anything else (null, a string, a
/// number). Never fails, so one odd column cannot fail the controls decode.
fn lenient_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
    Ok(v.as_bool())
}

/// The workload-census switch from a decoded response. PURE.
/// [`CensusSwitchAnswer::Unreadable`] when coord says it could not read its
/// controls or sent no controls object; otherwise what the object states.
fn workload_census_answer_from(body: &FleetPolicyResponse) -> CensusSwitchAnswer {
    if body.controls_available == Some(false) {
        return CensusSwitchAnswer::Unreadable;
    }
    match body.controls.as_ref() {
        Some(controls) => CensusSwitchAnswer::Stated(controls.workload_census_enabled),
        None => CensusSwitchAnswer::Unreadable,
    }
}

/// One control column → a floor this runner will honour. PURE.
///
/// - Absent / SQL NULL ⇒ `None`. "No override, never zero" is what the column
///   comment on the migration says, and it is the whole reason this returns an
///   `Option` instead of a `u64` with a zero default.
/// - NEGATIVE ⇒ `None`. Coord's `validate()` rejects a negative byte floor at
///   the door, so this can only arrive from a hand-edited row — and the failure
///   mode of `as u64` on a negative is a floor of ~18 exabytes, which would
///   block every spawn on every machine in the tenant. An impossible value is
///   UNKNOWN, and UNKNOWN contributes nothing.
/// - Zero ⇒ `Some(0)`, preserved rather than folded into `None`: the fleet is
///   entitled to say zero, and saying it changes nothing, because the effective
///   floor is a `max` that already contains the hardcoded default.
///
/// The SIGN is all this checks. An absurd *positive* — the column is a `BIGINT`
/// and coord's `validate()` rejects only negatives, so `i64::MAX` is a legal row
/// — is not filtered here, because this function's job is decoding one column
/// and "how high may a floor be?" is a policy question about the *effective*
/// floor, which is composed of three terms. It is answered once, downstream, by
/// [`crate::resource_guard::SESSION_FLOOR_MAX_BYTES`], which caps the fold and
/// therefore bounds a local override and a fleet column with the same number.
fn floor_bytes(v: Option<i64>) -> Option<u64> {
    v.and_then(|b| u64::try_from(b).ok())
}

/// One control column → a thread CEILING this runner will honour. PURE.
///
/// The same three rules as [`floor_bytes`], read in the inverted direction:
/// absent ⇒ `None`, negative ⇒ `None` (an impossible value is UNKNOWN, and
/// `as u32` on a negative would produce a ~4-billion ceiling that never trips —
/// on a ceiling lane the sign error fails silently OPEN rather than closed, so
/// it is if anything easier to miss), and a value that does not fit a `u32` ⇒
/// `None` for the same reason.
///
/// Zero is preserved as `Some(0)` rather than folded into `None`, exactly as
/// [`floor_bytes`] preserves a zero floor: the fleet is entitled to say zero,
/// and saying it cannot make this machine unspawnable, because the effective
/// ceiling is a `min` that is clamped up at
/// [`crate::resource_guard::THREAD_CEILING_MIN`].
fn thread_ceiling(v: Option<i64>) -> Option<u32> {
    v.and_then(|n| u32::try_from(n).ok())
}

/// Fold a decoded response into the lane-separated floors to cache. PURE.
///
/// Every path that is not "coord handed us a controls object with these fields
/// populated" yields `SessionFloorsByLane::default()` — no floors — because
/// that is the value with no consequence. That includes the path that runs
/// today, before coord ships its half: `controls` present, the four fields
/// absent.
fn session_floors_from(body: &FleetPolicyResponse) -> SessionFloorsByLane {
    // Coord explicitly said it cannot read the columns. `controls` is `null` in
    // that case anyway; reading the flag makes the intent legible instead of
    // inferring it from a null.
    if body.controls_available == Some(false) {
        return SessionFloorsByLane::default();
    }
    let Some(controls) = body.controls.as_ref() else {
        return SessionFloorsByLane::default();
    };
    SessionFloorsByLane {
        host: SessionFloors {
            warn_free_bytes: floor_bytes(controls.min_free_bytes_sessions_host),
            critical_free_bytes: floor_bytes(controls.min_free_bytes_sessions_critical_host),
            ..SessionFloors::default()
        },
        wsl: SessionFloors {
            warn_free_bytes: floor_bytes(controls.min_free_bytes_sessions_wsl),
            critical_free_bytes: floor_bytes(controls.min_free_bytes_sessions_critical_wsl),
            ..SessionFloors::default()
        },
        threads: SessionFloors {
            warn_thread_count: thread_ceiling(controls.max_threads_sessions),
            critical_thread_count: thread_ceiling(controls.max_threads_sessions_critical),
            ..SessionFloors::default()
        },
    }
}

/// Compact, log-friendly rendering of the cached floors.
///
/// An absent floor prints `unset`, never `0`. The log line is the only place an
/// operator can see whether a fleet floor is missing or genuinely zero, and
/// printing UNKNOWN as `0` in the one surface that exists to answer that
/// question would be the same lie the type system is arranged to prevent.
fn describe_floors(floors: &SessionFloorsByLane) -> String {
    fn one(v: Option<u64>) -> String {
        v.map_or_else(|| "unset".to_string(), |b| b.to_string())
    }
    fn count(v: Option<u32>) -> String {
        v.map_or_else(|| "unset".to_string(), |n| n.to_string())
    }
    format!(
        "host warn={} critical={}, wsl warn={} critical={}, threads warn={} critical={}",
        one(floors.host.warn_free_bytes),
        one(floors.host.critical_free_bytes),
        one(floors.wsl.warn_free_bytes),
        one(floors.wsl.critical_free_bytes),
        count(floors.threads.warn_thread_count),
        count(floors.threads.critical_thread_count),
    )
}

/// Subset of coord's `GET /health` response we read for the capability probe.
///
/// Coord ships a `capabilities` object (parallel coord PR), e.g.
/// `{"capabilities":{"install_signatures":true,"fleet_policy":true}}`. We read
/// ONLY `fleet_policy` to decide whether this poller should run at all.
///
/// FAIL-SAFE DECODE (the absent-field=capable default): `capabilities` is
/// `Option` so a coord that PREDATES the field (no `capabilities` key) decodes
/// to `None` ⇒ we ASSUME capable and poll as normal. Within `capabilities`,
/// `fleet_policy` is `Option<bool>` so only an EXPLICIT `false` disables the
/// poller; an absent `fleet_policy` key (coord ships other caps but not this
/// one yet) also assumes capable. We never break against a coord that doesn't
/// know the field.
#[derive(Debug, Clone, serde::Deserialize)]
struct HealthResponse {
    #[serde(default)]
    capabilities: Option<Capabilities>,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct Capabilities {
    #[serde(default)]
    fleet_policy: Option<bool>,
}

// ===========================================================================
// Poller state + supervised loop
// ===========================================================================

/// State for the fleet-policy poller task. Owns the shutdown channel + join
/// handle so the boot entry can stop / restart it. (No kick channel: unlike
/// the refresher there's no event that needs to wake it early — the policy is
/// pull-only on a fixed cadence.)
pub struct PollerState {
    shutdown_tx: watch::Sender<bool>,
    task_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl PollerState {
    /// Stop the poller task, giving it up to 3 seconds to shut down cleanly.
    pub async fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.task_handle.lock().await.take() {
            match tokio::time::timeout(Duration::from_secs(3), handle).await {
                Ok(_) => info!("Fleet-policy poller stopped gracefully"),
                Err(_) => {
                    warn!("Fleet-policy poller did not stop in 3s; shutdown signal sent, moving on")
                }
            }
        }
    }
}

/// Spawn the poller task. Returns the state handle so the caller can stop it.
pub fn start_poller(api_state: Arc<ApiState>) -> Arc<PollerState> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // SUPERVISOR. Same rationale as `device_jwt_refresher::start_refresher`:
    // `poller_loop` is long-lived and should only RETURN on shutdown. A bare
    // panic would PERMANENTLY freeze BOTH caches at their last values (which,
    // worse, could be a stale `gate` after the operator turned the policy off
    // — leaving every terminal blocking installs — or a stale session floor the
    // fleet has since lowered). Supervise it so a panic/wedge self-heals
    // instead of requiring a runner restart.
    let shutdown_rx_loop = shutdown_rx.clone();
    let task_handle = crate::mcp::task_supervisor::spawn_supervised(
        "Fleet-policy poller",
        shutdown_rx,
        move || poller_loop(api_state.clone(), shutdown_rx_loop.clone()),
    );

    Arc::new(PollerState {
        shutdown_tx,
        task_handle: Mutex::new(Some(task_handle)),
    })
}

/// Outcome of a single poll attempt. Factored out so the loop's logging stays
/// edge-triggered (log only on a transition, never every tick).
///
/// SHARED by all three LEVEL-carrying domains ([`DOMAIN`],
/// [`PLAN_CAPTURE_DOMAIN`] and [`ACCOUNT_SELECTION_DOMAIN`]) — they cache
/// different vocabularies but classify
/// coord's answers identically, and one enum is what keeps them from drifting
/// apart on what a 404 means. ([`CONTROLS_DOMAIN`] needs its own because it
/// carries floors, not a level.)
#[derive(Debug, Clone, PartialEq, Eq)]
enum PollOutcome {
    /// Coord returned 2xx with a level — cache updated to this value.
    Updated(String),
    /// Coord returned 2xx and said NO ROW exists for the domain
    /// (`resolved_scope == "none"`) — an authoritative answer whose content is
    /// the domain's own default. Produced by the plan-capture
    /// ([`plan_capture_outcome_for_body`]) and account-selection
    /// ([`account_selection_outcome_for_body`]) domains; the interception
    /// domain never yields it and treats it as its fail-safe if it ever did.
    UpdatedNoRow,
    /// No device JWT yet (unpaired) — poll skipped, cache untouched.
    SkippedNoJwt,
    /// Coord said 401 / 404 / auth-required — the interception cache RESETS to
    /// `off`. Never produced for plan capture, which classifies 401/404 as
    /// [`PollOutcome::Kept`] (see `plan_capture_outcome_for_error`); should one
    /// arrive there it writes nothing.
    ResetOff(u16),
    /// Network / decode / other non-2xx error — LAST-GOOD value kept.
    Kept(String),
}

/// Outcome of a single poll of the [`CONTROLS_DOMAIN`]. Same four arms as
/// [`PollOutcome`], carrying the floors instead of a level — the two caches
/// share one fail-safe contract, and sharing the SHAPE of the outcome is what
/// keeps them from drifting apart the next time one of them is edited.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ControlsOutcome {
    /// Coord returned 2xx — cache replaced with these controls (possibly "no
    /// floors", which is a legitimate answer, not an error): the floors, the
    /// `osHealth` thresholds and the workload-census switch, all from the same
    /// controls object.
    Updated(FleetResourceControls),
    /// No device JWT yet (unpaired) — poll skipped, cache untouched.
    SkippedNoJwt,
    /// Coord said 401 / 404 — floors RESET to none and the `osHealth`
    /// thresholds to the compiled defaults (fail-safe); the census switch keeps
    /// an explicit `false` ([`next_workload_census_switch`]).
    Reset(u16),
    /// Network / decode / other non-2xx error — LAST-GOOD floors kept.
    Kept(String),
}

/// Why a fetch produced no body.
///
/// Factored out so both domains map coord's answers onto their caches through
/// ONE decision: a 401 resets, an error keeps, an absent JWT skips. The two
/// caches are allowed to hold different values; they are not allowed to disagree
/// about what a 404 means.
#[derive(Debug, Clone)]
pub(crate) enum FetchError {
    /// No device JWT yet — this runner is unpaired.
    NoJwt,
    /// Coord said 401 / 404: the policy is absent, or this device isn't
    /// authorized.
    AuthOrAbsent(u16),
    /// Network / decode / other non-2xx, with the operator-readable detail.
    Failed(String),
}

/// Outcome of the one-shot capability probe done at poller start.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CapabilityCheck {
    /// Coord advertises `capabilities` and `fleet_policy` is EXPLICITLY false —
    /// the ONLY case that disables the poller.
    Disabled,
    /// Capable: coord said `fleet_policy:true`, OR `fleet_policy` was absent
    /// from a present `capabilities`, OR there was no `capabilities` field at
    /// all (older coord), OR the probe errored. Fail-safe — when in doubt, poll.
    Capable,
}

/// One-shot `GET /health` capability probe (§5). Decides whether this poller
/// should run at all by reading coord's `capabilities.fleet_policy`.
///
/// DEFENSIVE / FAIL-SAFE CONTRACT:
/// - `fleet_policy == Some(false)` (explicitly disabled) ⇒ [`CapabilityCheck::Disabled`].
/// - `fleet_policy == Some(true)` ⇒ Capable.
/// - `fleet_policy` ABSENT but `capabilities` present ⇒ Capable (coord ships
///   other caps but not this flag yet — don't disable).
/// - NO `capabilities` field at all (coord predates it) ⇒ Capable.
/// - ANY error (request / non-2xx / decode) ⇒ Capable. We never disable the
///   poller because we couldn't reach `/health`. (The coord base itself can no
///   longer fail to resolve: `profiles::coord_base_with_source` always yields
///   one.)
async fn check_fleet_policy_capability() -> CapabilityCheck {
    let (base, _coord_base_source) = qontinui_runner_lib::profiles::coord_base_with_source();
    let url = format!("{}/health", base.trim_end_matches('/'));

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(_) => return CapabilityCheck::Capable,
    };

    // `/health` is an unauthenticated liveness endpoint — no Bearer needed.
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(_) => return CapabilityCheck::Capable,
    };
    if !resp.status().is_success() {
        return CapabilityCheck::Capable;
    }
    let body: HealthResponse = match resp.json().await {
        Ok(b) => b,
        Err(_) => return CapabilityCheck::Capable,
    };

    match body.capabilities {
        // capabilities present + fleet_policy explicitly false ⇒ the only
        // disable case.
        Some(caps) if caps.fleet_policy == Some(false) => CapabilityCheck::Disabled,
        // capabilities present, fleet_policy true or absent ⇒ capable.
        // No capabilities field at all (older coord) ⇒ capable.
        _ => CapabilityCheck::Capable,
    }
}

/// Is `current` a TRANSITION away from the last outcome we logged? PURE.
///
/// The edge-trigger behind "degradation is logged ONCE, not every tick". Shared
/// by all three domains and factored out of the loop so the property is
/// testable — a steady state must emit exactly one line however many ticks it
/// spans, and `None` (nothing logged yet) is always a transition.
fn is_new_outcome<T: PartialEq>(last: Option<&T>, current: &T) -> bool {
    last != Some(current)
}

async fn poller_loop(_api_state: Arc<ApiState>, mut shutdown_rx: watch::Receiver<bool>) {
    // §5 capability gate (one-shot at start): if coord EXPLICITLY advertises it
    // lacks the fleet_policy capability, stay off and don't poll. Any other
    // outcome (capable, absent flag, no capabilities field, or any probe error)
    // proceeds to poll as normal — defensive default never breaks against an
    // older coord that predates the `capabilities` field.
    //
    // We do NOT `return` on Disabled: the task supervisor respawns any loop that
    // returns without a shutdown signal (task_supervisor.rs:108), which would
    // re-run this probe + re-log every backoff window. Instead we log ONCE and
    // PARK on the shutdown channel — every cache already reads its default
    // (interception `off`, plan capture `record`), or, for the command-safety
    // rewrite, the last answer restored from disk, so a non-polling parked loop
    // is exactly "hold what we start with".
    if check_fleet_policy_capability().await == CapabilityCheck::Disabled {
        info!(
            "fleet_policy_poller: coord lacks fleet_policy capability — not polling; \
             interception stays {DEFAULT_MODE}, plan capture stays at its default \
             {PLAN_CAPTURE_DEFAULT_LEVEL} for the session prompt, and plan-capture writes stay \
             held (no authoritative answer); command-safety rewrite stays at its last \
             restored answer, else on"
        );
        // Park until shutdown (every cache keeps what it started with).
        let _ = shutdown_rx.changed().await;
        info!("Fleet-policy poller shutting down (was parked: coord lacks capability)");
        return;
    }

    info!(
        "Fleet-policy poller started (domains={DOMAIN},{CONTROLS_DOMAIN},{PLAN_CAPTURE_DOMAIN},\
         {ACCOUNT_SELECTION_DOMAIN},{PERMISSION_AUTO_ACCEPT_DOMAIN},{}, egress_*×6, interval={}s, \
         fail-safe defaults: mode={DEFAULT_MODE}, session floors unset, account selection unset \
         (local mode governs), permission auto-accept unanswered (nothing accepted); domain \
         default: plan capture={PLAN_CAPTURE_DEFAULT_LEVEL}, plan-capture writes held until \
         coord answers)",
        command_safety::DOMAIN,
        POLL_INTERVAL.as_secs()
    );

    // Edge-trigger degradation logs: remember the LAST outcome class we logged
    // so a steady-state (e.g. repeated SkippedNoJwt while unpaired, or repeated
    // network errors) emits exactly one line, not one per tick. One per cache:
    // the two domains fail independently (coord can serve the interception level
    // from a deployment whose control columns are not provisioned), so a shared
    // marker would suppress one cache's transition because the other's had
    // already been logged.
    let mut last_logged: Option<PollOutcome> = None;
    let mut last_logged_controls: Option<ControlsOutcome> = None;
    // A KEY, not an outcome — see `plan_capture_log_key` for why the whole
    // value is the wrong thing to compare for this domain.
    let mut last_logged_plan_capture: Option<String> = None;
    let mut last_logged_account_selection: Option<String> = None;
    let mut last_logged_permission_auto_accept: Option<String> = None;
    let mut command_safety_memory = command_safety::PollMemory::default();
    // One key PER DOCUMENT: the three session-briefing documents fail
    // independently (coord can serve one and 404 another), so a shared marker
    // would suppress one document's transition because another's was logged.
    let mut last_logged_briefings: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    // One key PER EGRESS FLOW, for the same reason.
    let mut last_logged_egress: std::collections::HashMap<
        (Option<uuid::Uuid>, crate::egress::Flow),
        String,
    > = std::collections::HashMap::new();

    loop {
        if *shutdown_rx.borrow() {
            info!("Fleet-policy poller shutting down");
            return;
        }

        let outcome = poll_once().await;

        // Apply the cache effect.
        match &outcome {
            PollOutcome::Updated(level) => set_mode(level),
            // `poll_once` never yields the no-row arm; if it ever did, the
            // interception domain's default is `off`, same as a reset.
            PollOutcome::ResetOff(_) | PollOutcome::UpdatedNoRow => set_mode(DEFAULT_MODE),
            // Skipped / Kept leave the cache as-is (last-good or default).
            PollOutcome::SkippedNoJwt | PollOutcome::Kept(_) => {}
        }

        // Log only on a class change so we don't spam every 45s.
        let changed = is_new_outcome(last_logged.as_ref(), &outcome);
        if changed {
            match &outcome {
                PollOutcome::Updated(level) => {
                    info!("fleet_policy_poller: effective install-interception level = {level}");
                }
                PollOutcome::UpdatedNoRow => {
                    info!(
                        "fleet_policy_poller: coord reported no {DOMAIN} row — interception \
                         mode stays {DEFAULT_MODE}"
                    );
                }
                PollOutcome::SkippedNoJwt => {
                    info!(
                        "fleet_policy_poller: no device JWT yet (unpaired) — skipping poll, \
                         interception mode stays {DEFAULT_MODE}"
                    );
                }
                PollOutcome::ResetOff(status) => {
                    warn!(
                        "fleet_policy_poller: coord returned {status} (auth/absent) — \
                         resetting interception mode to {DEFAULT_MODE} (fail-safe, never gate)"
                    );
                }
                PollOutcome::Kept(err) => {
                    // `err` now carries the full source chain from the fetchers
                    // above; the egress block says whether this process was out
                    // of sockets when it failed.
                    warn!(
                        "fleet_policy_poller: poll failed ({err}) — keeping last-good \
                         interception mode ({}) {}",
                        effective_install_intercept_mode(),
                        crate::util::egress_context::snapshot_line(
                            crate::util::egress_context::EgressClient::FleetPolicyPoller
                        )
                    );
                }
            }
            last_logged = Some(outcome);
        }

        // Second domain: the tenant-wide session-protection floors. Polled after
        // the interception level and applied to its own cache, so neither
        // domain's failure can withhold the other's answer.
        let controls_outcome = poll_controls_once().await;

        match &controls_outcome {
            ControlsOutcome::Updated(controls) => {
                set_floors(controls.floors);
                crate::os_health::set_fleet_controls(*controls.os_health);
            }
            ControlsOutcome::Reset(_) => {
                set_floors(SessionFloorsByLane::default());
                crate::os_health::set_fleet_controls(crate::os_health::OsHealthControls::default());
            }
            // Skipped / Kept leave the cache as-is (last-good or "no floors").
            ControlsOutcome::SkippedNoJwt | ControlsOutcome::Kept(_) => {}
        }
        set_workload_census_enabled(next_workload_census_switch(
            workload_census_switch(),
            &controls_outcome,
        ));

        let controls_changed = is_new_outcome(last_logged_controls.as_ref(), &controls_outcome);
        if controls_changed {
            match &controls_outcome {
                ControlsOutcome::Updated(controls) => {
                    info!(
                        "fleet_policy_poller: fleet session floors ({}) = {}; osHealth controls = {:?} (None = compiled default); workload census = {}",
                        CONTROLS_DOMAIN,
                        describe_floors(&controls.floors),
                        controls.os_health,
                        match controls.workload_census {
                            CensusSwitchAnswer::Stated(Some(false)) => "off (tenant)",
                            CensusSwitchAnswer::Stated(Some(true)) => "on (tenant)",
                            CensusSwitchAnswer::Stated(None) => "on (no fleet opinion)",
                            CensusSwitchAnswer::Unreadable => {
                                "unknown (controls unreadable; an explicit tenant `off` is kept)"
                            }
                        }
                    );
                }
                ControlsOutcome::SkippedNoJwt => {
                    info!(
                        "fleet_policy_poller: no device JWT yet (unpaired) — skipping the \
                         {CONTROLS_DOMAIN} poll, session floors stay unset (the runner's own \
                         local + hardcoded floors still apply)"
                    );
                }
                ControlsOutcome::Reset(status) => {
                    warn!(
                        "fleet_policy_poller: coord returned {status} for {CONTROLS_DOMAIN} \
                         (auth/absent) — clearing the cached fleet session floors (fail-safe: \
                         no fleet term, never a zero floor); an explicit tenant `off` for the \
                         workload census is kept"
                    );
                }
                ControlsOutcome::Kept(err) => {
                    warn!(
                        "fleet_policy_poller: {CONTROLS_DOMAIN} poll failed ({err}) — keeping \
                         last-good fleet session floors"
                    );
                }
            }
            last_logged_controls = Some(controls_outcome);
        }

        // Third domain: the tenant-wide plan-capture level. Polled and applied
        // to its own cache for the same reason as the second — no domain's
        // failure may withhold another's answer.
        let PlanCapturePoll {
            outcome: plan_capture_outcome,
            resolved_scope,
        } = poll_plan_capture_once().await;

        // The cache effect IS the fail-safe contract, so it lives in a pure,
        // tested function rather than in this `match`. `None` ⇒ no write at
        // all: Skipped / Kept leave the cache exactly as it was, taking no
        // write lock, exactly like the two sibling domains.
        if let Some(next_level) = next_plan_capture_level(&plan_capture_outcome) {
            set_plan_capture_level(&next_level);
        }
        // The scope moves only with a successful answer — a reset or a kept
        // failure says nothing new about which row (if any) is in force.
        if is_authoritative_plan_capture_answer(&plan_capture_outcome) {
            set_plan_capture_scope(resolved_scope);
            set_plan_capture_answered(true);
        }

        // Keyed, not compared whole — see `plan_capture_log_key`.
        let plan_capture_key = plan_capture_log_key(&plan_capture_outcome);
        if is_new_outcome(last_logged_plan_capture.as_ref(), &plan_capture_key) {
            match &plan_capture_outcome {
                PollOutcome::Updated(level) => {
                    info!(
                        "fleet_policy_poller: effective plan-capture level ({PLAN_CAPTURE_DOMAIN}) \
                         = {level} (briefing clause {})",
                        if level == PLAN_CAPTURE_RECORD {
                            "injected"
                        } else {
                            "omitted"
                        }
                    );
                }
                PollOutcome::UpdatedNoRow => {
                    info!(
                        "fleet_policy_poller: coord reported no {PLAN_CAPTURE_DOMAIN} row for \
                         this tenant (resolved_scope={RESOLVED_SCOPE_NONE}) — the domain default \
                         {PLAN_CAPTURE_RECORD} applies (briefing clause injected); pick a level \
                         at /admin/coord/plan-library to write an explicit row"
                    );
                }
                PollOutcome::SkippedNoJwt => {
                    info!(
                        "fleet_policy_poller: no device JWT yet (unpaired) — skipping the \
                         {PLAN_CAPTURE_DOMAIN} poll, plan-capture level stays at its \
                         current value ({})",
                        effective_plan_capture_level()
                    );
                }
                PollOutcome::ResetOff(status) => {
                    // Unreachable for this domain (401/404 classify as
                    // `Kept`); logged honestly should that ever change.
                    warn!(
                        "fleet_policy_poller: coord returned {status} for {PLAN_CAPTURE_DOMAIN} \
                         — not a tenant answer, keeping plan-capture level ({})",
                        effective_plan_capture_level()
                    );
                }
                PollOutcome::Kept(err) => {
                    warn!(
                        "fleet_policy_poller: {PLAN_CAPTURE_DOMAIN} poll failed ({err}) — keeping \
                         last-good plan-capture level ({})",
                        effective_plan_capture_level()
                    );
                }
            }
            last_logged_plan_capture = Some(plan_capture_key);
        }

        // Fifth cache: the tenant-wide fleet account-selection mode. Its own
        // request and its own cache, so no other domain's failure withholds it.
        let account_selection_outcome = poll_account_selection_once().await;
        if let Some(next_mode) = next_account_selection(&account_selection_outcome) {
            set_account_selection_mode(next_mode);
        }
        if is_account_selection_answer(&account_selection_outcome) {
            ACCOUNT_SELECTION_ANSWERED.store(true, Ordering::Release);
        }
        // The same outcome-shaped key as plan capture: a varying error message
        // must not reopen the edge every tick.
        let account_selection_key = plan_capture_log_key(&account_selection_outcome);
        if is_new_outcome(
            last_logged_account_selection.as_ref(),
            &account_selection_key,
        ) {
            match &account_selection_outcome {
                PollOutcome::Updated(level) => {
                    let mode = normalize_account_selection_level(Some(level));
                    info!(
                        "fleet_policy_poller: fleet account-selection mode \
                         ({ACCOUNT_SELECTION_DOMAIN}) = {}{} — applies to every UNPINNED machine",
                        describe_account_selection(mode),
                        if mode.is_none() {
                            format!(" (coord sent unrecognised level {level:?})")
                        } else {
                            String::new()
                        }
                    );
                    // A fleet-wide `manual` is force-applied like any other
                    // mode, but `manual` means "spawn on THIS machine's
                    // configured config_dir" — an unpinned machine without one
                    // has no account to spawn on. Said once, loudly, on the
                    // transition, so the operator's PUT is not a silent outage.
                    if mode == Some(AccountSelectionMode::Manual) {
                        // Pin and config_dir from ONE document (the
                        // roster-overlaid settings): a pinned machine is not
                        // governed by the fleet, so it has nothing to warn about.
                        let cli = crate::settings::get_ai_settings().claude_cli;
                        let no_local_dir = cli
                            .config_dir
                            .as_deref()
                            .is_none_or(|d| d.trim().is_empty());
                        if !cli.account_selection_pinned && no_local_dir {
                            warn!(
                                "fleet_policy_poller: the fleet says {ACCOUNT_SELECTION_DOMAIN}=manual \
                                 and this machine is not pinned, but it has NO local config_dir — \
                                 spawns will find no account until one is configured or the \
                                 machine is pinned"
                            );
                        }
                    }
                }
                PollOutcome::UpdatedNoRow => {
                    info!(
                        "fleet_policy_poller: coord reported no {ACCOUNT_SELECTION_DOMAIN} row \
                         for this tenant (resolved_scope={RESOLVED_SCOPE_NONE}) — no fleet \
                         opinion, each machine's local mode governs"
                    );
                }
                PollOutcome::SkippedNoJwt => {
                    info!(
                        "fleet_policy_poller: no device JWT yet (unpaired) — skipping the \
                         {ACCOUNT_SELECTION_DOMAIN} poll, the local mode governs"
                    );
                }
                PollOutcome::ResetOff(status) => {
                    info!(
                        "fleet_policy_poller: coord returned {status} for \
                         {ACCOUNT_SELECTION_DOMAIN} (auth/absent) — reset to no fleet opinion, \
                         the local mode governs"
                    );
                }
                PollOutcome::Kept(err) => {
                    warn!(
                        "fleet_policy_poller: {ACCOUNT_SELECTION_DOMAIN} poll failed ({err}) — \
                         keeping last-good fleet account-selection mode ({})",
                        describe_account_selection(fleet_account_selection_mode())
                    );
                }
            }
            last_logged_account_selection = Some(account_selection_key);
        }

        // Sixth cache: the tenant-wide permission auto-accept dial. Its own
        // request and its own cache, so no other domain's failure withholds it;
        // a flip reaches RUNNING sessions within one tick, because the pad reads
        // the cache per prompt rather than at spawn.
        let permission_auto_accept_poll = poll_permission_auto_accept_once().await;
        apply_permission_auto_accept_poll(&permission_auto_accept_poll, chrono::Utc::now());
        let permission_auto_accept_outcome = permission_auto_accept_poll.outcome;
        let permission_auto_accept_key = plan_capture_log_key(&permission_auto_accept_outcome);
        if is_new_outcome(
            last_logged_permission_auto_accept.as_ref(),
            &permission_auto_accept_key,
        ) {
            match &permission_auto_accept_outcome {
                PollOutcome::Updated(level) => {
                    info!(
                        "fleet_policy_poller: permission auto-accept ({PERMISSION_AUTO_ACCEPT_DOMAIN}) \
                         = {} (resolved_scope={}) — runner sessions' PermissionRequest dialogs are {}",
                        if level.is_empty() { "(unrecognised level)" } else { level },
                        permission_auto_accept_poll
                            .resolved_scope
                            .as_deref()
                            .unwrap_or("(absent)"),
                        if level == PERMISSION_AUTO_ACCEPT_ON {
                            "auto-accepted (outside the never-answered classes)"
                        } else {
                            "left to the dialog"
                        }
                    );
                }
                PollOutcome::UpdatedNoRow => {
                    info!(
                        "fleet_policy_poller: coord answered {PERMISSION_AUTO_ACCEPT_DOMAIN} with no \
                         level — dialogs are left to the dialog"
                    );
                }
                PollOutcome::SkippedNoJwt => {
                    info!(
                        "fleet_policy_poller: no device JWT yet (unpaired) — skipping the \
                         {PERMISSION_AUTO_ACCEPT_DOMAIN} poll; nothing is auto-accepted until \
                         coord answers"
                    );
                }
                PollOutcome::ResetOff(status) => {
                    warn!(
                        "fleet_policy_poller: coord returned {status} for \
                         {PERMISSION_AUTO_ACCEPT_DOMAIN} — keeping the last-good level"
                    );
                }
                PollOutcome::Kept(err) => {
                    warn!(
                        "fleet_policy_poller: {PERMISSION_AUTO_ACCEPT_DOMAIN} poll failed ({err}) — \
                         keeping the last-good level"
                    );
                }
            }
            last_logged_permission_auto_accept = Some(permission_auto_accept_key);
        }

        // Eighth cache: the command-safety rewrite dial.
        command_safety::poll_once(&mut command_safety_memory).await;

        // Fourth cache: the three operator-editable session-briefing documents.
        // ONE conditional LIST GET per tick — coord validates `If-None-Match`
        // on the list route only — plus a body fetch for a document whose
        // version moved. Steady state is a single 304, which is the same "one
        // extra GET per tick beats a second loop" trade `CONTROLS_DOMAIN`
        // already makes. Each document applies to its own cache entry and logs
        // on its own transition, so no document's failure withholds another's.
        poll_session_briefings_once(&mut last_logged_briefings).await;

        // Fifth: the six per-tenant egress switches (plan
        // 2026-10-10-spec-front-end-phase-9-generic-boundary Phase 7). Each
        // domain applies to its own slot and logs on its own transition.
        poll_egress_once(&mut last_logged_egress).await;

        // Sleep until the next tick, waking early on shutdown.
        tokio::select! {
            _ = shutdown_rx.changed() => {
                info!("Fleet-policy poller shutting down");
                return;
            }
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
        }
    }
}

/// One GET against coord for `domain`. Resolves the coord base the SAME way the
/// install-effects producer does (`profiles::coord_base_with_source()`) and
/// presents the device JWT from `AuthManager::get_access_token()` as the
/// `Authorization: Bearer` — the exact accessor `backend_relay` uses
/// (`backend_relay.rs:452`) to authenticate the device WS.
///
/// NET-NEW coord client (D4): the existing `device_jwt_refresher` talks to the
/// WEB-BACKEND proxy, not coord, so we issue our own GET here.
///
/// Parameterised by domain rather than duplicated per cache: the auth, the base
/// resolution and the 401/404-versus-error classification are the parts a second
/// copy would eventually get subtly wrong.
///
/// A 2xx answers the body beside the coord base it was asked of, so a cache
/// that serves what it read can say which coord served it.
async fn fetch_fleet_policy(domain: &str) -> Result<(FleetPolicyResponse, String), FetchError> {
    // Device JWT — same slot the relay reads as its Bearer (REPLACE-not-REVOKE
    // lifecycle owned by the refresher). Empty ⇒ unpaired ⇒ skip quietly.
    let device_jwt = match crate::auth::AuthManager::new().get_access_token() {
        Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => return Err(FetchError::NoJwt),
    };
    fetch_fleet_policy_with(domain, &device_jwt).await
}

/// [`fetch_fleet_policy`] presenting an explicit credential — the egress poll
/// asks once per tenant, each with that tenant's own slot.
async fn fetch_fleet_policy_with(
    domain: &str,
    device_jwt: &str,
) -> Result<(FleetPolicyResponse, String), FetchError> {
    fetch_coord_json_with(&format!("/coord/fleet-policy?domain={domain}"), device_jwt).await
}

/// One device-JWT GET against coord, decoded as `T` — the HTTP half every poll
/// in this module shares, and the one the recurring-agent reconciler
/// (`crate::recurring_agent_reconciler`) reuses rather than building a second
/// client stack. `path_and_query` starts with `/`. A 2xx answers the body
/// beside the coord base it was asked of.
///
/// Classification is the module's: 401 / 404 are [`FetchError::AuthOrAbsent`],
/// any other non-2xx, a transport error or an undecodable body is
/// [`FetchError::Failed`]. A caller's fail-safe decides what each means.
pub(crate) async fn fetch_coord_json_with<T: serde::de::DeserializeOwned>(
    path_and_query: &str,
    device_jwt: &str,
) -> Result<(T, String), FetchError> {
    // coord base — identical source-of-truth chain to the producer's
    // `coord_base()` (env COORD_HTTP_URL → profile coord_url → default).
    let (base, _coord_base_source) = qontinui_runner_lib::profiles::coord_base_with_source();
    let url = format!("{}{path_and_query}", base.trim_end_matches('/'));

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => return Err(FetchError::Failed(format!("client build: {e}"))),
    };

    let resp = match client.get(&url).bearer_auth(device_jwt).send().await {
        Ok(r) => r,
        Err(e) => {
            crate::util::egress_context::record_failure(
                crate::util::egress_context::EgressClient::FleetPolicyPoller,
            );
            return Err(FetchError::Failed(format!(
                "request: {}",
                crate::util::error_chain::error_chain(&e)
            )));
        }
    };

    let status = resp.status();
    // Auth / absent ⇒ the caller's fail-safe reset (NEVER gate, NEVER a floor).
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::NOT_FOUND {
        return Err(FetchError::AuthOrAbsent(status.as_u16()));
    }
    if !status.is_success() {
        return Err(FetchError::Failed(format!(
            "coord status {}",
            status.as_u16()
        )));
    }

    resp.json()
        .await
        .map(|body| (body, base))
        .map_err(|e| FetchError::Failed(format!("decode: {e}")))
}

/// Normalize coord's `effective_level` onto the three levels this runner acts
/// on. PURE.
///
/// Absent / null / empty ⇒ coord's documented "off when absent" contract — off,
/// as a cache update rather than an error. Anything unrecognised ⇒ off too:
/// never honor a level we cannot identify as a gate trigger.
fn normalize_level(raw: Option<&str>) -> String {
    let level = raw
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_MODE.to_string());
    match level.as_str() {
        "off" | "observe" | "gate" => level,
        _ => DEFAULT_MODE.to_string(),
    }
}

/// Map a fetch failure onto the level-cache outcome it implies. PURE.
///
/// Shared by both level-carrying domains so "a 401/404 resets, a network error
/// keeps, an absent JWT skips" is decided in exactly one place.
fn level_outcome_for_error(err: FetchError) -> PollOutcome {
    match err {
        FetchError::NoJwt => PollOutcome::SkippedNoJwt,
        FetchError::AuthOrAbsent(status) => PollOutcome::ResetOff(status),
        FetchError::Failed(e) => PollOutcome::Kept(e),
    }
}

/// One poll of the [`DOMAIN`] (install-interception) cache.
async fn poll_once() -> PollOutcome {
    match fetch_fleet_policy(DOMAIN).await {
        Ok((body, _base)) => PollOutcome::Updated(normalize_level(body.effective_level.as_deref())),
        Err(e) => level_outcome_for_error(e),
    }
}

/// What one plan-capture poll yields: the cache outcome plus the scope coord
/// reported beside it (`None` on any non-2xx, and on a coord that predates the
/// field).
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlanCapturePoll {
    outcome: PollOutcome,
    resolved_scope: Option<String>,
}

/// Classify a 2xx plan-capture body. PURE.
///
/// `resolved_scope == "none"` is coord saying, authoritatively, that NO row
/// exists and its domain default applied — [`PollOutcome::UpdatedNoRow`], which
/// [`next_plan_capture_level`] maps to `record` whatever level string rode
/// along (D3). Any other 2xx is [`PollOutcome::Updated`] with the normalized
/// level: an explicit `off` row is `off`, and an absent or unrecognised level
/// is `off` too — coord answering "nothing recognisable" is a real answer, and
/// the real answer is "do not instruct".
fn plan_capture_outcome_for_body(body: &FleetPolicyResponse) -> PollOutcome {
    if body.resolved_scope.as_deref().map(str::trim) == Some(RESOLVED_SCOPE_NONE) {
        return PollOutcome::UpdatedNoRow;
    }
    PollOutcome::Updated(normalize_plan_capture_level(
        body.effective_level.as_deref(),
    ))
}

/// Map a fetch failure onto the PLAN-CAPTURE cache outcome. PURE.
///
/// The shared [`level_outcome_for_error`] resets on any 401/404, and that is
/// still right for the interception domain. For plan capture (D3 of plan
/// 2026-09-03-…-on-by-default) a **401 is non-authoritative** — a credential
/// failure says nothing about the tenant's policy — so it KEEPS last-known-good
/// instead: served policy `engineering-priorities` `capability-ships-enabled`
/// bounds that "someone who turned a feature off must never have it turn back
/// on because a poll 401'd", and the mirror holds too — a `record` that a 401
/// collapsed to `off` is the runner silently vetoing the policy authority.
///
/// A **404 keeps too**. Current coord never answers 404 for "no row" — that is
/// a 2xx with `resolved_scope: "none"` (`get_fleet_policy`) — so a 404 is a
/// route that is not mounted, a wrong base URL, or a load balancer mid-deploy:
/// again nothing about the tenant. Resetting on it to the `record` default
/// would turn an explicit `off` back on. Applied HERE and not in the shared
/// mapper because `poll_once` calls that mapper too.
fn plan_capture_outcome_for_error(err: FetchError) -> PollOutcome {
    match err {
        FetchError::AuthOrAbsent(401) => PollOutcome::Kept(
            "coord rejected the device token (401) — non-authoritative for the tenant's \
             plan_capture policy, keeping last-good"
                .to_string(),
        ),
        FetchError::AuthOrAbsent(status) => PollOutcome::Kept(format!(
            "coord answered {status} — not a statement about the tenant's plan_capture policy \
             (no-row is a 2xx), keeping last-good"
        )),
        other => level_outcome_for_error(other),
    }
}

/// One poll of the [`PLAN_CAPTURE_DOMAIN`] cache.
///
/// See [`plan_capture_outcome_for_body`] for the 2xx arms and
/// [`plan_capture_outcome_for_error`] for why a 401 keeps rather than resets.
///
/// Note the response also carries `controls` / `drain` / `current_version`
/// blocks read from the unrelated `fleet_resources` row (coord's `read_controls`
/// answers with the tenant's controls whichever domain was asked for). Those are
/// NOT this domain's values and nothing here reads them.
async fn poll_plan_capture_once() -> PlanCapturePoll {
    match fetch_fleet_policy(PLAN_CAPTURE_DOMAIN).await {
        Ok((body, _base)) => PlanCapturePoll {
            outcome: plan_capture_outcome_for_body(&body),
            resolved_scope: body.resolved_scope.map(|s| s.trim().to_string()),
        },
        Err(e) => PlanCapturePoll {
            outcome: plan_capture_outcome_for_error(e),
            resolved_scope: None,
        },
    }
}

/// Classify a 2xx account-selection body. PURE.
///
/// `resolved_scope == "none"` is coord saying no row exists and its domain
/// default applied — for an unlisted domain that default is `off`, which is
/// not a mode — so it is [`PollOutcome::UpdatedNoRow`], which
/// [`next_account_selection`] maps to "no fleet opinion" whatever level string
/// rode along. Any other 2xx is [`PollOutcome::Updated`] carrying the level as
/// coord sent it (trimmed; empty when absent); [`next_account_selection`]
/// normalizes it, so an unrecognised level is "no opinion" too.
fn account_selection_outcome_for_body(body: &FleetPolicyResponse) -> PollOutcome {
    if body.resolved_scope.as_deref().map(str::trim) == Some(RESOLVED_SCOPE_NONE) {
        return PollOutcome::UpdatedNoRow;
    }
    PollOutcome::Updated(
        body.effective_level
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
    )
}

/// Map a fetch failure onto the ACCOUNT-SELECTION cache outcome. PURE.
///
/// The shared [`level_outcome_for_error`] for everything but a **401**, which
/// KEEPS last-good (like [`plan_capture_outcome_for_error`]): a rejected device
/// token says nothing about the tenant's policy, and resetting on it would make
/// every unpinned machine's account rotation flip to its local mode and back
/// each time the ~4h device JWT lapses before the refresher replaces it. A 404
/// still resets to "no fleet opinion".
fn account_selection_outcome_for_error(err: FetchError) -> PollOutcome {
    match err {
        FetchError::AuthOrAbsent(401) => PollOutcome::Kept(
            "coord rejected the device token (401) — non-authoritative for the tenant's \
             account_selection_mode policy, keeping last-good"
                .to_string(),
        ),
        other => level_outcome_for_error(other),
    }
}

/// One poll of the [`ACCOUNT_SELECTION_DOMAIN`] cache. See
/// [`account_selection_outcome_for_body`] for the 2xx arms and
/// [`account_selection_outcome_for_error`] for why a 401 keeps.
async fn poll_account_selection_once() -> PollOutcome {
    match fetch_fleet_policy(ACCOUNT_SELECTION_DOMAIN).await {
        Ok((body, _base)) => account_selection_outcome_for_body(&body),
        Err(e) => account_selection_outcome_for_error(e),
    }
}

/// What one egress-domain poll means for the switch cache. PURE.
///
/// A 2xx is classified by [`crate::egress::classify_coord_answer`]: a tenant
/// row or a self-hosted deployment's default is a decision, coord's product
/// default is "no opinion" (clears the scope so the profile answers), and a
/// 2xx from a coord that predates the egress family (no `default_source`)
/// marks the scope answered without overriding a held decision. A FAILED
/// fetch — unpaired, a 401/404, a network error, a 5xx — is `None`: coord gave
/// no answer, so nothing is recorded or persisted and an unanswered tenant
/// stays UNKNOWN (refusing).
fn egress_answer_for(
    result: &Result<FleetPolicyResponse, FetchError>,
) -> Option<crate::egress::CoordAnswer> {
    let body = result.as_ref().ok()?;
    Some(crate::egress::classify_coord_answer(
        body.effective_level.as_deref(),
        body.resolved_scope.as_deref(),
        body.default_source.as_deref(),
    ))
}

/// The scope a poll's answers are filed under: this coord, and the tenant the
/// PRESENTED credential names (its `tenant_id` claim) — the tenant coord
/// actually answered for. A claimless credential files under the requested
/// tenant, which is sound ONLY because of the precondition
/// `auth::legacy_token_serves_tenant` enforces before the bearer selector
/// hands one out: the per-tenant slot store was read and holds no slot for
/// that tenant, AND the device's binding count was MEASURED as exactly one. On
/// a multi-binding device (or an unreadable `paired_user.json`) a claimless
/// token is refused, so it never reaches this function for a second tenant.
fn egress_poll_scope(
    base: &str,
    presented_bearer: Option<&str>,
    requested_tenant: Option<uuid::Uuid>,
) -> crate::egress::ScopeKey {
    let claim = presented_bearer.and_then(crate::auth::jwt_tenant_claim);
    crate::egress::ScopeKey::new(base, claim.or(requested_tenant))
}

/// Every tenant this device may hold a credential for: the per-tenant slots,
/// the default binding, and the tenant the default slot's credential names —
/// with whether the enumeration was COMPLETE. Blocking (secure-storage and
/// paired_user.json reads).
fn egress_poll_tenants() -> (Vec<uuid::Uuid>, bool) {
    let am = crate::auth::AuthManager::new();
    let slots = am.try_list_tenant_device_jwt_tenants().map_err(|e| {
        warn!("fleet_policy_poller: egress: tenant slots unreadable ({e:#})");
    });
    enumerate_bound_tenants(
        slots,
        crate::auth::default_binding_tenant_probe(),
        am.probe_access_token(),
    )
}

/// The bound-tenant enumeration over what the three credential sources read.
/// PURE. COMPLETE only when every source was read and answered definitely:
/// an unreadable slot store, an UNKNOWN binding read, an unreadable token
/// store, or a present token that names no tenant (whose owner is therefore
/// unknown) each make it incomplete — so only a fully read, genuinely
/// credential-less device can come out as unbound.
fn enumerate_bound_tenants(
    slots: Result<Vec<uuid::Uuid>, ()>,
    binding: crate::auth::BindingTenantRead,
    token: crate::secure_storage::StoredTokenRead,
) -> (Vec<uuid::Uuid>, bool) {
    use crate::auth::BindingTenantRead;
    use crate::secure_storage::StoredTokenRead;
    let mut tenants = std::collections::BTreeSet::new();
    let mut complete = true;
    match slots {
        Ok(s) => tenants.extend(s),
        Err(()) => complete = false,
    }
    match binding {
        BindingTenantRead::Bound(t) => {
            tenants.insert(t);
        }
        BindingTenantRead::Unbound => {}
        BindingTenantRead::Unknown => complete = false,
    }
    match token {
        StoredTokenRead::Present(token) => match crate::auth::jwt_tenant_claim(&token) {
            Some(t) => {
                tenants.insert(t);
            }
            None => complete = false,
        },
        StoredTokenRead::Absent => {}
        StoredTokenRead::Unreadable(_) => complete = false,
    }
    (tenants.into_iter().collect(), complete)
}

/// The edge-trigger key for one egress poll: the class plus the level, so a
/// flip logs and a steady state does not.
fn egress_log_key(result: &Result<FleetPolicyResponse, FetchError>) -> String {
    use crate::egress::CoordAnswer;
    match result {
        Err(FetchError::NoJwt) => "unpaired".to_string(),
        Err(FetchError::AuthOrAbsent(status)) => format!("status:{status}"),
        Err(FetchError::Failed(_)) => "failed".to_string(),
        Ok(_) => match egress_answer_for(result) {
            Some(CoordAnswer::Authoritative(d)) => {
                format!("answer:{}:{}", d.level.as_str(), d.decided_by.as_str())
            }
            Some(CoordAnswer::NoOpinion) => "product-default".to_string(),
            Some(CoordAnswer::NotAnEgressAnswer) | None => "coord-predates-egress".to_string(),
        },
    }
}

/// Apply one egress poll result for `flow` in `scope` to `state`.
fn apply_egress_result(
    state: &crate::egress::EgressState,
    scope: &crate::egress::ScopeKey,
    flow: crate::egress::Flow,
    result: &Result<FleetPolicyResponse, FetchError>,
) {
    if let Some(answer) = egress_answer_for(result) {
        state.apply_coord_answer(scope, flow, answer);
    }
}

/// Poll the six egress domains for EVERY tenant this device holds a
/// credential for — each with that tenant's own credential, the six GETs per
/// tenant concurrently — and file every answer under (this coord, the tenant
/// the presented credential names). A tenant with no usable credential is not
/// asked, so its switches stay UNKNOWN and fail closed (`egress` module doc).
///
/// The default scope is moved to (this coord, the tenant a new session is
/// stamped with) — the same resolver the session paths use. The move takes
/// effect once coord has answered for it; until then the stricter applies.
async fn poll_egress_once(
    last_logged: &mut std::collections::HashMap<(Option<uuid::Uuid>, crate::egress::Flow), String>,
) {
    let (base, _source) = qontinui_runner_lib::profiles::coord_base_with_source();
    let default_tenant = spawn_blocking_tracked(crate::session::resolve_new_session_tenant)
        .await
        .ok()
        .flatten();
    // Every bound tenant, each paired with ITS OWN slot credential (blocking
    // secure-storage reads, so off the async runtime).
    // A join failure is an incomplete enumeration (nothing merged).
    let (targets, enumeration_complete) = spawn_blocking_tracked(|| {
        let (tenants, complete) = egress_poll_tenants();
        let targets = tenants
            .into_iter()
            .map(|tenant| (tenant, crate::auth::device_bearer_for(Some(&tenant))))
            .collect::<Vec<_>>();
        (targets, complete)
    })
    .await
    .unwrap_or_default();
    poll_egress_with(
        crate::egress::global_state(),
        &base,
        default_tenant,
        targets,
        enumeration_complete,
        |domain, bearer| async move {
            fetch_fleet_policy_with(domain, &bearer)
                .await
                .map(|(body, _base)| body)
        },
        last_logged,
    )
    .await;
}

/// The body of [`poll_egress_once`] over injected parts: the switch state,
/// the coord base, the default tenant, every bound tenant with the credential
/// to present for it (`None` = no usable credential), and the fetcher.
async fn poll_egress_with<F, Fut>(
    state: &crate::egress::EgressState,
    base: &str,
    default_tenant: Option<uuid::Uuid>,
    targets: Vec<(uuid::Uuid, Option<String>)>,
    enumeration_complete: bool,
    fetch: F,
    last_logged: &mut std::collections::HashMap<(Option<uuid::Uuid>, crate::egress::Flow), String>,
) where
    F: Fn(&'static str, String) -> Fut,
    Fut: std::future::Future<Output = Result<FleetPolicyResponse, FetchError>>,
{
    state.set_current_scope(crate::egress::ScopeKey::new(base, default_tenant));
    // Merged, never replaced: a failed or partial enumeration cannot shrink
    // the set the strictest rule is taken across.
    state.record_bound_enumeration(
        targets.iter().map(|(t, _)| *t).collect(),
        enumeration_complete,
    );

    for (tenant, bearer) in targets {
        let Some(bearer) = bearer else {
            let key = (Some(tenant), crate::egress::Flow::TranscriptSync);
            if last_logged.get(&key).map(String::as_str) != Some("no-credential") {
                warn!(
                    "fleet_policy_poller: egress: no usable credential for tenant {tenant} — \
                     its switches stay UNKNOWN and every flow fails closed for its sessions"
                );
                last_logged.insert(key, "no-credential".to_string());
            }
            continue;
        };
        let scope = egress_poll_scope(base, Some(&bearer), Some(tenant));
        let fetch = &fetch;
        let results = futures::future::join_all(crate::egress::Flow::ALL.map(|flow| {
            let bearer = bearer.clone();
            async move { (flow, fetch(flow.domain(), bearer).await) }
        }))
        .await;

        for (flow, result) in results {
            apply_egress_result(state, &scope, flow, &result);
            let log_key = egress_log_key(&result);
            let slot = (scope.tenant_id, flow);
            if last_logged.get(&slot) == Some(&log_key) {
                continue;
            }
            let verdict = state.permit_for(flow, scope.tenant_id);
            let level = if verdict.allowed { "on" } else { "off" };
            let who = scope
                .tenant_id
                .map_or_else(|| "no tenant".to_string(), |t| format!("tenant {t}"));
            match &result {
                Ok(_) if log_key.starts_with("answer:") => info!(
                    "fleet_policy_poller: egress {} ({}) for {who} decided by coord ({log_key}) — {}",
                    flow.key(),
                    flow.domain(),
                    if verdict.allowed { "allowed" } else { "refused at the source" }
                ),
                Ok(_) if log_key == "product-default" => info!(
                    "fleet_policy_poller: coord has no row for {who} and applies its product \
                     default for {} — not a tenant decision; {} stays {level} (source={})",
                    flow.domain(),
                    flow.key(),
                    verdict.source.as_str()
                ),
                Ok(_) => info!(
                    "fleet_policy_poller: coord does not know {} yet (no default_source on its \
                     no-row answer) — {} for {who} stays {level} (source={})",
                    flow.domain(),
                    flow.key(),
                    verdict.source.as_str()
                ),
                Err(e) => warn!(
                    "fleet_policy_poller: {} poll for {who} gave no answer ({}) — {} stays {level} \
                     (source={})",
                    flow.domain(),
                    match e {
                        FetchError::NoJwt => "unpaired".to_string(),
                        FetchError::AuthOrAbsent(s) => format!("coord {s}"),
                        FetchError::Failed(m) => m.clone(),
                    },
                    flow.key(),
                    verdict.source.as_str()
                ),
            }
            last_logged.insert(slot, log_key);
        }
    }
}

/// One poll of the [`CONTROLS_DOMAIN`] (session-protection floors) cache.
///
/// A 2xx with no usable floors — which is what coord returns until BOTH the
/// qontinui-web migration and coord's `CONTROL_COLS` widening land — is
/// [`ControlsOutcome::Updated`] carrying no floors, NOT an error. That
/// distinction is the fail-safe: `Updated(none)` publishes "the fleet has no
/// opinion", while an error arm would preserve floors that are no longer
/// current.
async fn poll_controls_once() -> ControlsOutcome {
    controls_outcome(
        fetch_fleet_policy(CONTROLS_DOMAIN).await,
        record_capacity_model,
    )
}

/// [`poll_controls_once`]'s outcome of one fetch, recording through `record`
/// the capacity-model dial (cache #7) the answer carried, with the coord base
/// that answered.
fn controls_outcome(
    fetched: Result<(FleetPolicyResponse, String), FetchError>,
    record: impl FnOnce(&serde_json::Value, &str),
) -> ControlsOutcome {
    match fetched {
        Ok((body, coord_base)) => {
            // Cache #7 rides the same answer. Only a 2xx that carried a dial
            // records one; every other arm below leaves the last good dial.
            if let Some(dial) = capacity_model_from(&body) {
                record(dial, &coord_base);
            }
            ControlsOutcome::Updated(FleetResourceControls {
                floors: session_floors_from(&body),
                os_health: Box::new(os_health_controls_from(&body)),
                workload_census: workload_census_answer_from(&body),
            })
        }
        Err(FetchError::NoJwt) => ControlsOutcome::SkippedNoJwt,
        Err(FetchError::AuthOrAbsent(status)) => ControlsOutcome::Reset(status),
        Err(FetchError::Failed(e)) => ControlsOutcome::Kept(e),
    }
}

// ===========================================================================
// Boot entry — mirrors device_jwt_refresher::commands
// ===========================================================================

/// Global state holder + public boot surface. Same shape as
/// `device_jwt_refresher::commands` so the `mcp_api` call sites read alike.
pub mod commands {
    use super::*;

    static POLLER_STATE: OnceLock<tokio::sync::Mutex<Option<Arc<PollerState>>>> = OnceLock::new();

    fn get_holder() -> &'static tokio::sync::Mutex<Option<Arc<PollerState>>> {
        POLLER_STATE.get_or_init(|| tokio::sync::Mutex::new(None))
    }

    /// Idempotent start. If a live task already exists, no-op (the poller has
    /// no kick — it's a fixed-cadence pull). If the prior task ended, restart.
    /// Wired beside `auto_start_device_jwt_refresher` in `mcp_api::start_server`
    /// — runs ONCE per runner (device-scoped), supervised, regardless of agents.
    pub async fn auto_start_fleet_policy_poller(api_state: Arc<ApiState>) {
        let mut guard = get_holder().lock().await;

        if let Some(ref existing) = *guard {
            let handle_guard = existing.task_handle.lock().await;
            let is_alive = handle_guard.as_ref().is_some_and(|h| !h.is_finished());
            drop(handle_guard);
            if is_alive {
                info!("Fleet-policy poller already running; leaving it");
                return;
            }
            info!("Fleet-policy poller task has ended, restarting...");
            existing.stop().await;
            *guard = None;
        }

        info!("Starting fleet-policy poller");
        let state = start_poller(api_state);
        *guard = Some(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only an answer from coord marks the account-selection domain answered;
    /// an unpaired skip or a transient failure leaves the env capture's source
    /// `unknown`.
    #[test]
    fn account_selection_answer_classification() {
        assert!(is_account_selection_answer(&PollOutcome::Updated(
            "manual".into()
        )));
        assert!(is_account_selection_answer(&PollOutcome::UpdatedNoRow));
        assert!(is_account_selection_answer(&PollOutcome::ResetOff(401)));
        assert!(!is_account_selection_answer(&PollOutcome::SkippedNoJwt));
        assert!(!is_account_selection_answer(&PollOutcome::Kept(
            "timeout".into()
        )));
    }

    #[test]
    fn default_mode_constant_is_off() {
        // The fail-safe contract pin: the cache's resting/initial value is `off`
        // (NEVER gate before a successful poll). We assert the CONSTANT only —
        // NOT a live read of the shared process-global cache: that is
        // process-wide state the poll loop rewrites at runtime, so a live read
        // would assert on whatever it last held rather than on the contract.
        // (No test writes it: `install_effects_producer::run_with_base` takes
        // the effective mode as an explicit argument.)
        assert_eq!(DEFAULT_MODE, "off");
    }

    #[test]
    fn fresh_oncelock_initializes_to_off() {
        // Exercise the OnceLock init closure directly (a private throwaway lock,
        // not the shared global) so this is race-free: the cache MUST initialize
        // to the fail-safe default.
        let fresh = RwLock::new(DEFAULT_MODE.to_string());
        assert_eq!(*fresh.read().unwrap(), "off");
    }

    #[test]
    fn poll_interval_is_in_30_to_60s_window() {
        // Pin the cadence to the plan's window so a future "tune" has to update
        // this test and justify it in review.
        let s = POLL_INTERVAL.as_secs();
        assert!(
            (30..=60).contains(&s),
            "poll interval {s}s out of 30-60s window"
        );
    }

    #[test]
    fn unknown_level_is_normalized_off_via_response_shape() {
        // The decode + normalize path collapses an unrecognized level to off.
        // Calls the SHIPPING normalizer rather than a copy of it, so the test
        // cannot keep passing against logic the loop no longer runs.
        assert_eq!(normalize_level(Some("GATE")), "gate");
        assert_eq!(normalize_level(Some(" observe ")), "observe");
        assert_eq!(normalize_level(Some("bogus")), DEFAULT_MODE);
        assert_eq!(normalize_level(None), DEFAULT_MODE);
        assert_eq!(normalize_level(Some("")), DEFAULT_MODE);
    }

    #[test]
    fn capability_decode_disables_only_on_explicit_false() {
        // The §5 fail-safe contract: ONLY an explicit `fleet_policy:false`
        // disables the poller. Absent flag, no capabilities object, and a
        // decode of an older coord's body all ⇒ Capable (never break against a
        // coord that predates the field). We exercise the pure decision the
        // probe makes over the decoded `HealthResponse`.
        let decide = |json: &str| -> CapabilityCheck {
            let body: HealthResponse = serde_json::from_str(json).expect("decode");
            match body.capabilities {
                Some(caps) if caps.fleet_policy == Some(false) => CapabilityCheck::Disabled,
                _ => CapabilityCheck::Capable,
            }
        };

        // Explicit false ⇒ the ONLY disable case.
        assert_eq!(
            decide(r#"{"capabilities":{"fleet_policy":false}}"#),
            CapabilityCheck::Disabled
        );
        // Explicit true ⇒ capable.
        assert_eq!(
            decide(r#"{"capabilities":{"fleet_policy":true}}"#),
            CapabilityCheck::Capable
        );
        // capabilities present, fleet_policy absent (coord ships other caps but
        // not this flag) ⇒ capable.
        assert_eq!(
            decide(r#"{"capabilities":{"install_signatures":true}}"#),
            CapabilityCheck::Capable
        );
        // NO capabilities field at all (older coord predating the field) ⇒
        // capable — the defensive default that must never disable.
        assert_eq!(decide(r#"{"status":"ok"}"#), CapabilityCheck::Capable);
        // Empty body ⇒ capable.
        assert_eq!(decide(r#"{}"#), CapabilityCheck::Capable);
    }

    // =======================================================================
    // Capacity-model dial, cache #7 (plan 2026-11-05 D9)
    // =======================================================================

    /// The dial a `fleet_resources` answer carries is its `capacity_model`
    /// object, unchanged; `null` (coord could not read it), an absent field (an
    /// older coord) and another shape carry none — D9 forbids reading an unread
    /// dial as NULL's `enforce`.
    #[test]
    fn the_dial_is_the_capacity_model_object_and_an_unread_one_is_none() {
        let dial = serde_json::json!({
            "mode": "enforce", "mode_source": "default", "off_consumers": [],
            "ignored_off_consumers": [], "permitted_consumers": ["local_builds"],
            "consumers": ["local_builds"]
        });
        let with = serde_json::json!({"domain": "fleet_resources", "capacity_model": dial});
        let body: FleetPolicyResponse = serde_json::from_value(with).expect("decode");
        assert_eq!(capacity_model_from(&body), Some(&dial));
        for unread in [
            serde_json::json!({"domain": "fleet_resources", "capacity_model": null}),
            serde_json::json!({"domain": "fleet_resources"}),
            serde_json::json!({"domain": "fleet_resources", "capacity_model": "enforce"}),
        ] {
            let body: FleetPolicyResponse = serde_json::from_value(unread.clone()).expect("decode");
            assert_eq!(capacity_model_from(&body), None, "{unread}");
        }
    }

    /// A recorded dial is kept unchanged with when it was read, and a later
    /// one replaces it; nothing but a dial-carrying answer ever writes it, so
    /// an answer carrying none leaves the last good one standing.
    #[test]
    fn the_last_recorded_dial_is_kept_unchanged() {
        let cache = RwLock::new(None);
        let first = serde_json::json!({"mode": "off", "permitted_consumers": []});
        record_dial_in(&cache, &first, "https://coord.qontinui.io");
        let read = cache.read().unwrap().clone().expect("a recorded dial");
        assert_eq!(read.dial, first);
        assert_eq!(read.coord_base, "https://coord.qontinui.io");
        assert!(read.read_at <= chrono::Utc::now());
        let second =
            serde_json::json!({"mode": "enforce", "permitted_consumers": ["local_builds"]});
        record_dial_in(&cache, &second, "https://coord.qontinui.io");
        assert_eq!(
            cache.read().unwrap().as_ref().map(|r| &r.dial),
            Some(&second)
        );
    }

    /// The controls poll records the dial only from a 2xx that carried one:
    /// a null dial, an unpaired skip, a 401/404 reset and a failed poll record
    /// nothing, so the last good dial stands.
    #[test]
    fn only_a_dial_carrying_answer_records_the_dial() {
        let dial = serde_json::json!({"mode": "off", "permitted_consumers": []});
        let answer = |v: serde_json::Value| -> Result<(FleetPolicyResponse, String), FetchError> {
            Ok((
                serde_json::from_value(v).expect("decode"),
                "https://coord.qontinui.io".to_string(),
            ))
        };
        let mut recorded = Vec::new();
        let outcome = controls_outcome(
            answer(serde_json::json!({"domain": "fleet_resources", "capacity_model": dial})),
            |d, base| recorded.push((d.clone(), base.to_string())),
        );
        assert!(
            matches!(outcome, ControlsOutcome::Updated(..)),
            "{outcome:?}"
        );
        assert_eq!(
            recorded,
            vec![(dial, "https://coord.qontinui.io".to_string())],
            "the dial is recorded with the base that served it"
        );

        for fetched in [
            answer(serde_json::json!({"domain": "fleet_resources", "capacity_model": null})),
            Err(FetchError::NoJwt),
            Err(FetchError::AuthOrAbsent(404)),
            Err(FetchError::Failed("timeout".to_string())),
        ] {
            let mut wrote = false;
            controls_outcome(fetched, |_, _| wrote = true);
            assert!(!wrote, "only a dial-carrying 2xx records the dial");
        }
    }

    /// The dial is served as the poller read it, block unchanged, with when
    /// it was read and its age — a kept dial can be old, and that shows; with
    /// no reading it is UNKNOWN with why, never a default dial.
    #[test]
    fn the_dial_is_served_with_its_age_or_as_unknown() {
        let block = serde_json::json!({"mode": "enforce", "mode_source": "default",
                                       "permitted_consumers": ["local_builds"]});
        let read_at = chrono::Utc::now() - chrono::Duration::seconds(30);
        let reading = CapacityModelReading {
            dial: block.clone(),
            coord_base: "https://coord.qontinui.io".to_string(),
            read_at,
        };
        let known = dial_view(
            Some(reading.clone()),
            read_at + chrono::Duration::seconds(30),
        );
        assert_eq!(known["state"], "known");
        assert_eq!(known["value"], block, "the block, unchanged");
        assert_eq!(
            known["coord_base"], "https://coord.qontinui.io",
            "the coord that served it"
        );
        assert_eq!(known["age_secs"], 30.0);
        assert_eq!(
            known["read_at"],
            read_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        );
        // Kept for an hour with no newer dial: still served, and its age says so.
        let stale = dial_view(Some(reading.clone()), read_at + chrono::Duration::hours(1));
        assert_eq!(stale["age_secs"], 3600.0);
        // A wall clock stepped back never serves a negative age.
        assert_eq!(
            reading.age_secs(read_at - chrono::Duration::seconds(5)),
            0.0
        );

        let unknown = dial_view(None, chrono::Utc::now());
        assert_eq!(unknown["state"], "unknown");
        assert!(unknown.get("value").is_none(), "no default dial: {unknown}");
        assert!(unknown.get("coord_base").is_none(), "{unknown}");
        assert!(unknown["reason"]
            .as_str()
            .unwrap()
            .contains("legacy reader"));
    }

    // =======================================================================
    // Session-protection floors (plan Part B item 3)
    // =======================================================================

    /// Decode helper: the tests speak in coord's wire JSON, not in the struct,
    /// because the whole risk being tested is what an unfamiliar body decodes
    /// to.
    fn floors_of(json: &str) -> SessionFloorsByLane {
        let body: FleetPolicyResponse = serde_json::from_str(json).expect("decode");
        session_floors_from(&body)
    }

    fn census_switch_of(json: &str) -> CensusSwitchAnswer {
        let body: FleetPolicyResponse = serde_json::from_str(json).expect("decode");
        workload_census_answer_from(&body)
    }

    /// Tri-state, absent = on: only an explicit `false` is an opinion that
    /// turns the census off, and an odd value must not cost the floors. An
    /// unreadable controls block is UNKNOWN, never "no opinion".
    #[test]
    fn the_workload_census_switch_decodes_tolerantly() {
        use CensusSwitchAnswer::{Stated, Unreadable};
        assert_eq!(
            census_switch_of(
                r#"{"controls_available":true,"controls":{"workload_census_enabled":false}}"#
            ),
            Stated(Some(false))
        );
        assert_eq!(
            census_switch_of(
                r#"{"controls_available":true,"controls":{"workload_census_enabled":true}}"#
            ),
            Stated(Some(true))
        );
        assert_eq!(
            census_switch_of(
                r#"{"controls_available":true,"controls":{"workload_census_enabled":null}}"#
            ),
            Stated(None)
        );
        assert_eq!(
            census_switch_of(r#"{"controls_available":true,"controls":{}}"#),
            Stated(None)
        );
        assert_eq!(
            census_switch_of(
                r#"{"controls_available":false,"controls":{"workload_census_enabled":false}}"#
            ),
            Unreadable
        );
        assert_eq!(
            census_switch_of(r#"{"controls_available":false,"controls":null}"#),
            Unreadable
        );
        assert_eq!(
            census_switch_of(r#"{"controls_available":true}"#),
            Unreadable
        );
        let odd = r#"{"controls_available":true,
            "controls":{"workload_census_enabled":"no","min_free_bytes_sessions_host":4096}}"#;
        assert_eq!(census_switch_of(odd), Stated(None));
        assert_eq!(floors_of(odd).host.warn_free_bytes, Some(4096));
    }

    /// An explicit tenant `off` survives a 401 / 404 reset; only an answer
    /// lifts it. A tenant that never answered stays on.
    #[test]
    fn an_explicit_census_off_survives_a_reset() {
        let updated = |v: Option<bool>| {
            ControlsOutcome::Updated(FleetResourceControls {
                floors: SessionFloorsByLane::default(),
                os_health: Box::default(),
                workload_census: CensusSwitchAnswer::Stated(v),
            })
        };
        for status in [401, 404] {
            let reset = ControlsOutcome::Reset(status);
            assert_eq!(
                next_workload_census_switch(Some(false), &reset),
                Some(false)
            );
            assert_eq!(next_workload_census_switch(Some(true), &reset), None);
            assert_eq!(
                next_workload_census_switch(None, &reset),
                None,
                "never answered: on"
            );
        }
        let kept = ControlsOutcome::Kept("timeout".to_string());
        assert_eq!(next_workload_census_switch(Some(false), &kept), Some(false));
        assert_eq!(
            next_workload_census_switch(Some(false), &ControlsOutcome::SkippedNoJwt),
            Some(false)
        );
        assert_eq!(
            next_workload_census_switch(Some(false), &updated(Some(true))),
            Some(true)
        );
        assert_eq!(
            next_workload_census_switch(Some(false), &updated(None)),
            None
        );
        assert_eq!(
            next_workload_census_switch(None, &updated(Some(false))),
            Some(false)
        );
    }

    /// A 2xx whose controls coord could not read (`controls_available: false`)
    /// is UNKNOWN, not "no opinion": it must not lift an explicit tenant `off`
    /// (the off-switch would fail open), and it behaves like a reset otherwise.
    #[test]
    fn an_explicit_census_off_survives_an_unreadable_controls_answer() {
        let unreadable = ControlsOutcome::Updated(FleetResourceControls {
            floors: SessionFloorsByLane::default(),
            os_health: Box::default(),
            workload_census: census_switch_of(
                r#"{"domain":"fleet_resources","controls_available":false,"controls":null}"#,
            ),
        });
        assert_eq!(
            next_workload_census_switch(Some(false), &unreadable),
            Some(false)
        );
        assert_eq!(next_workload_census_switch(Some(true), &unreadable), None);
        assert_eq!(
            next_workload_census_switch(None, &unreadable),
            None,
            "never answered: on"
        );
    }

    #[test]
    fn controls_domain_is_the_one_that_owns_the_columns() {
        // Pinned against coord's `fleet_policy::CONTROLS_DOMAIN`. If coord
        // renames the domain, the poller silently caches nothing — a test that
        // states the name is the cheapest place for that to be noticed.
        assert_eq!(CONTROLS_DOMAIN, "fleet_resources");
        // …and the interception domain is untouched by this generalization:
        // `install_effects_producer::post_run` reads its cache
        // synchronously and must keep working byte-for-byte.
        assert_eq!(DOMAIN, "install_interception");
    }

    #[test]
    fn fresh_floor_cache_holds_no_fleet_opinion() {
        // Exercise the OnceLock init value directly (a private throwaway, not
        // the shared global) so this is race-free. Before the first poll the
        // fleet term must contribute NOTHING on either lane.
        let fresh = SessionFloorsByLane::default();
        assert_eq!(fresh.host, SessionFloors::default());
        assert_eq!(fresh.wsl, SessionFloors::default());
        assert_eq!(fresh.host.warn_free_bytes, None);
        assert_eq!(fresh.host.critical_free_bytes, None);
    }

    #[test]
    fn all_four_floors_decode_onto_their_own_lanes() {
        // The lanes must not be crossed: the host warn floor is host-lane free
        // commit, the WSL warn floor is that VM's available memory, and a gate
        // judging one against the other is the failure mode
        // `fleet::resource_sample`'s docs exist to prevent.
        let floors = floors_of(
            r#"{"domain":"fleet_resources","controls_available":true,
                "controls":{"min_free_bytes_sessions_host":3221225472,
                            "min_free_bytes_sessions_wsl":2147483648,
                            "min_free_bytes_sessions_critical_host":1610612736,
                            "min_free_bytes_sessions_critical_wsl":1073741824}}"#,
        );
        assert_eq!(floors.host.warn_free_bytes, Some(3 * 1024 * 1024 * 1024));
        assert_eq!(
            floors.host.critical_free_bytes,
            Some(3 * 1024 * 1024 * 1024 / 2)
        );
        assert_eq!(floors.wsl.warn_free_bytes, Some(2 * 1024 * 1024 * 1024));
        assert_eq!(floors.wsl.critical_free_bytes, Some(1024 * 1024 * 1024));
        // …and the thread lane stays empty: this payload states no ceiling, and
        // an unstated ceiling is UNKNOWN, never a value.
        assert_eq!(floors.threads, SessionFloors::default());
    }

    /// The thread lane's wire fields, exercised against a payload **coord does
    /// not send today**.
    ///
    /// The spawn gate's thread ceiling (plan
    /// `2026-08-30-load-aware-spawn-admission-control`) is plumbed end to end
    /// while coord has no column to publish it from, so the live value is always
    /// `None` and the fold degrades to `min(local, hardcoded)`. This test is the
    /// only place that difference is observable: it proves the runner half is
    /// finished and will start honouring the term the day coord grows the
    /// column, rather than needing a second change then. `max_threads_sessions`
    /// is the name reserved for it.
    #[test]
    fn the_dormant_thread_ceilings_decode_when_coord_starts_sending_them() {
        let floors = floors_of(
            r#"{"domain":"fleet_resources","controls_available":true,
                "controls":{"max_threads_sessions":220,
                            "max_threads_sessions_critical":360}}"#,
        );
        assert_eq!(floors.threads.warn_thread_count, Some(220));
        assert_eq!(floors.threads.critical_thread_count, Some(360));
        // A count is not a byte floor: the thread lane carries no bytes and the
        // memory lanes carry no counts, whatever the payload says.
        assert_eq!(floors.threads.warn_free_bytes, None);
        assert_eq!(floors.host, SessionFloors::default());

        // A NEGATIVE count is impossible, so it is UNKNOWN — and the failure it
        // prevents is worse on a ceiling lane than on a floor one: `as u32` on
        // -1 is 4294967295, a ceiling nothing ever trips, so the sign error
        // would fail silently OPEN.
        let negative = floors_of(
            r#"{"domain":"fleet_resources","controls_available":true,
                "controls":{"max_threads_sessions":-1}}"#,
        );
        assert_eq!(negative.threads.warn_thread_count, None);
    }

    /// THE PATH THAT RUNS TODAY. qontinui-web's `sess_guard_01` revision and
    /// coord's `CONTROL_COLS` widening are both still open, so coord answers
    /// with a `controls` object carrying the SIX older §D1 controls and none of
    /// the four floor columns. That must decode cleanly to "no fleet opinion" —
    /// not to a decode error (which would spam the log and keep stale floors)
    /// and not to zeros (which would name a floor of zero, disabling the guard).
    #[test]
    fn controls_without_the_floor_columns_yields_no_floors() {
        let floors = floors_of(
            r#"{"domain":"fleet_resources","effective_level":"off",
                "controls_available":true,
                "controls":{"min_free_mem_bytes_host":8589934592,
                            "min_free_mem_bytes_wsl":null,
                            "min_free_disk_bytes":21474836480,
                            "max_concurrent_builds_override":2,
                            "sample_interval_secs":30,
                            "sample_retention_days":14}}"#,
        );
        assert_eq!(floors, SessionFloorsByLane::default());
    }

    /// A partially-populated controls object contributes only what it stated.
    /// The unstated fields stay UNKNOWN rather than inheriting their sibling.
    #[test]
    fn a_partial_controls_object_contributes_only_what_it_states() {
        let floors = floors_of(
            r#"{"controls_available":true,
                "controls":{"min_free_bytes_sessions_host":4294967296}}"#,
        );
        assert_eq!(floors.host.warn_free_bytes, Some(4 * 1024 * 1024 * 1024));
        assert_eq!(floors.host.critical_free_bytes, None);
        assert_eq!(floors.wsl, SessionFloors::default());
    }

    #[test]
    fn an_unprovisioned_or_absent_controls_object_yields_no_floors() {
        // Coord could not read the columns at all (pre-migration deployment).
        assert_eq!(
            floors_of(r#"{"controls_available":false,"controls":null}"#),
            SessionFloorsByLane::default()
        );
        // Explicit null with no flag.
        assert_eq!(
            floors_of(r#"{"controls":null}"#),
            SessionFloorsByLane::default()
        );
        // The key absent entirely (an older coord that predates §D1).
        assert_eq!(
            floors_of(r#"{"domain":"fleet_resources","effective_level":"off"}"#),
            SessionFloorsByLane::default()
        );
        // An empty body — the degenerate case that must still be harmless.
        assert_eq!(floors_of(r#"{}"#), SessionFloorsByLane::default());
        // `controls_available:false` WINS over a populated object: coord saying
        // it cannot read the columns is not a reading.
        assert_eq!(
            floors_of(
                r#"{"controls_available":false,
                    "controls":{"min_free_bytes_sessions_host":3221225472}}"#
            ),
            SessionFloorsByLane::default()
        );
    }

    /// A negative floor can only arrive from a hand-edited row (coord's
    /// `validate()` rejects it), and `as u64` would turn it into ~18 exabytes —
    /// a floor no machine can clear, blocking every spawn in the tenant. An
    /// impossible value is UNKNOWN.
    #[test]
    fn a_negative_floor_is_unknown_not_an_exabyte() {
        let floors = floors_of(
            r#"{"controls_available":true,
                "controls":{"min_free_bytes_sessions_host":-1,
                            "min_free_bytes_sessions_critical_host":-9223372036854775808}}"#,
        );
        assert_eq!(floors.host.warn_free_bytes, None);
        assert_eq!(floors.host.critical_free_bytes, None);
        assert_eq!(floor_bytes(Some(-1)), None);
        assert_eq!(floor_bytes(None), None);
        assert_eq!(
            floor_bytes(Some(i64::MAX)),
            Some(9_223_372_036_854_775_807_u64)
        );
    }

    /// Zero is preserved rather than collapsed to `None`: the fleet may state
    /// it, and stating it changes nothing, because the effective floor is a
    /// `max` that already contains the hardcoded default. Collapsing it would
    /// hide a real (if inert) fleet statement from the log line.
    #[test]
    fn a_zero_floor_is_kept_as_a_stated_zero() {
        let floors = floors_of(
            r#"{"controls_available":true,
                "controls":{"min_free_bytes_sessions_host":0}}"#,
        );
        assert_eq!(floors.host.warn_free_bytes, Some(0));
    }

    fn os_controls_of(json: &str) -> crate::os_health::OsHealthControls {
        let body: FleetPolicyResponse = serde_json::from_str(json).expect("decodes");
        os_health_controls_from(&body)
    }

    /// The eight S7–S9 controls decode by their coord column names; absent and
    /// NULL are `None` (compiled default), and an unreadable controls object
    /// yields no override at all.
    #[test]
    fn os_health_controls_decode_by_column_name_and_absent_is_none() {
        let c = os_controls_of(
            r#"{"controls_available":true,
                "controls":{"kernel_token_objects_warn":1000,
                            "kernel_token_objects_breach":5000,
                            "kernel_token_slope_warn_per_hour":100,
                            "kernel_pool_warn_bytes":1073741824,
                            "kernel_pool_breach_bytes":2147483648,
                            "kernel_nonpaged_warn_bytes":536870912,
                            "spawn_p50_warn_ms":10,
                            "spawn_p50_breach_ms":20,
                            "min_free_bytes_sessions_host":3221225472}}"#,
        );
        assert_eq!(
            c,
            crate::os_health::OsHealthControls {
                kernel_token_objects_warn: Some(1000),
                kernel_token_objects_breach: Some(5000),
                kernel_token_slope_warn_per_hour: Some(100),
                kernel_pool_warn_bytes: Some(1_073_741_824),
                kernel_pool_breach_bytes: Some(2_147_483_648),
                kernel_nonpaged_warn_bytes: Some(536_870_912),
                spawn_p50_warn_ms: Some(10),
                spawn_p50_breach_ms: Some(20),
            }
        );
        let partial = os_controls_of(
            r#"{"controls_available":true,
                "controls":{"spawn_p50_breach_ms":500,"kernel_token_objects_warn":null}}"#,
        );
        assert_eq!(partial.spawn_p50_breach_ms, Some(500));
        assert_eq!(partial.kernel_token_objects_warn, None);
        assert_eq!(partial.kernel_pool_warn_bytes, None);
        let none = crate::os_health::OsHealthControls::default();
        assert_eq!(
            os_controls_of(r#"{"controls_available":false,"controls":{"spawn_p50_warn_ms":1}}"#),
            none
        );
        assert_eq!(os_controls_of(r#"{"controls":null}"#), none);
        assert_eq!(os_controls_of("{}"), none);
    }

    #[test]
    fn floors_are_selected_by_lane_and_an_unknown_lane_gets_none() {
        use crate::fleet::resource_sample::Lane;

        let floors = SessionFloorsByLane {
            host: SessionFloors {
                warn_free_bytes: Some(7),
                critical_free_bytes: Some(3),
                ..SessionFloors::default()
            },
            wsl: SessionFloors {
                warn_free_bytes: Some(11),
                critical_free_bytes: None,
                ..SessionFloors::default()
            },
            threads: SessionFloors {
                warn_thread_count: Some(300),
                ..SessionFloors::default()
            },
        };
        assert_eq!(
            floors.for_lane(Lane::Host.as_str()).warn_free_bytes,
            Some(7)
        );
        assert_eq!(
            floors.for_lane(Lane::Wsl.as_str()).warn_free_bytes,
            Some(11)
        );
        // The thread lane is selected by the SAME key mechanism, and it carries
        // counts rather than bytes — a lane's reading is judged against its own
        // lane's limits or against nothing.
        assert_eq!(
            floors.for_lane(Lane::Threads.as_str()).warn_thread_count,
            Some(300)
        );
        assert_eq!(
            floors.for_lane(Lane::Host.as_str()).warn_thread_count,
            None,
            "a memory lane never carries a thread ceiling"
        );
        // An unrecognised lane must get NO floors rather than a neighbouring
        // lane's — never compare one lane's reading to another lane's floor.
        assert_eq!(floors.for_lane("hyperv"), SessionFloors::default());
        assert_eq!(floors.for_lane(""), SessionFloors::default());
    }

    #[test]
    fn the_log_line_says_unset_never_zero() {
        // An operator reading the log must be able to tell "the fleet set no
        // floor" from "the fleet set a floor of 0" — printing both as `0` is
        // exactly the confusion the `Option` exists to prevent.
        let none = describe_floors(&SessionFloorsByLane::default());
        assert_eq!(
            none,
            "host warn=unset critical=unset, wsl warn=unset critical=unset, \
             threads warn=unset critical=unset"
        );

        let zeroed = SessionFloorsByLane {
            host: SessionFloors {
                warn_free_bytes: Some(0),
                critical_free_bytes: None,
                ..SessionFloors::default()
            },
            wsl: SessionFloors::default(),
            threads: SessionFloors::default(),
        };
        assert!(
            describe_floors(&zeroed).starts_with("host warn=0 critical=unset"),
            "a stated zero must print as 0: {}",
            describe_floors(&zeroed)
        );
    }

    // =======================================================================
    // Plan capture (2026-08-10-plan-and-prompt-library-in-web, Phase 4)
    // =======================================================================

    #[test]
    fn plan_capture_domain_and_default_are_pinned() {
        // The domain name is the whole contract with coord — it is opaque TEXT
        // there, so a typo produces a permanent 404: the level would sit at its
        // `record` default and the write paths would stay UNANSWERED forever,
        // with no error anywhere. State it.
        assert_eq!(PLAN_CAPTURE_DOMAIN, "plan_capture");
        assert_eq!(PLAN_CAPTURE_DEFAULT_LEVEL, "record");
        assert_eq!(PLAN_CAPTURE_UNRECOGNISED_LEVEL, "off");
        assert_eq!(PLAN_CAPTURE_RECORD, "record");
        // …and the two pre-existing domains are untouched by this addition.
        assert_eq!(DOMAIN, "install_interception");
        assert_eq!(CONTROLS_DOMAIN, "fleet_resources");
    }

    #[test]
    fn fresh_plan_capture_cache_initializes_to_record() {
        // Calls the SHIPPING init (`new_plan_capture_cache`, the very function
        // the OnceLock is seeded with) against a throwaway lock, so this is
        // race-free AND cannot keep passing if the real initial value moves.
        // This is the arm that decides what a runner that has never reached
        // coord does — the operator's 2026-09-24 decision is that capture is ON
        // until the tenant says otherwise.
        let fresh = new_plan_capture_cache();
        assert_eq!(*fresh.read().unwrap(), "record");
        // …and read back through the shipping reader too.
        assert_eq!(read_cached_level(&fresh, "sentinel-never-used"), "record");
    }

    #[test]
    fn only_the_exact_word_record_turns_plan_capture_on() {
        // Calls the SHIPPING normalizer, not a copy.
        assert_eq!(normalize_plan_capture_level(Some("record")), "record");
        assert_eq!(normalize_plan_capture_level(Some("RECORD")), "record");
        assert_eq!(normalize_plan_capture_level(Some("  Record ")), "record");
        // Explicit off.
        assert_eq!(normalize_plan_capture_level(Some("off")), "off");
        // The OTHER domain's vocabulary means nothing here — `gate` must not be
        // read as "an on-ish level, close enough".
        assert_eq!(normalize_plan_capture_level(Some("observe")), "off");
        assert_eq!(normalize_plan_capture_level(Some("gate")), "off");
        // Typos, empties and absence all collapse to off — the UNRECOGNISED
        // level, deliberately not the `record` domain default.
        assert_eq!(normalize_plan_capture_level(Some("recording")), "off");
        assert_eq!(normalize_plan_capture_level(Some("recor")), "off");
        assert_eq!(normalize_plan_capture_level(Some("")), "off");
        assert_eq!(normalize_plan_capture_level(Some("   ")), "off");
        assert_eq!(normalize_plan_capture_level(None), "off");
    }

    #[test]
    fn plan_capture_fail_safe_contract_holds_on_every_arm() {
        // The four arms of the D7 fail-safe contract, asserted against the
        // SHIPPING transition function the loop calls. `None` is the contract's
        // "cache untouched" — literally no write, not a last-good round trip.

        // 2xx with a level ⇒ that level, whichever way it moves.
        assert_eq!(
            next_plan_capture_level(&PollOutcome::Updated("record".into())),
            Some("record".to_string())
        );
        assert_eq!(
            next_plan_capture_level(&PollOutcome::Updated("off".into())),
            Some("off".to_string())
        );

        // Poll ERROR ⇒ NO write, so whatever the cache holds is kept.
        assert_eq!(
            next_plan_capture_level(&PollOutcome::Kept("request: timeout".into())),
            None
        );
        assert_eq!(
            next_plan_capture_level(&PollOutcome::Kept("decode: eof".into())),
            None
        );

        // 404 ⇒ NO write: current coord answers no-row as a 2xx, so a 404 is
        // a routing fault, not a tenant answer. Classified as `Kept` before
        // the transition, and a stray `ResetOff` writes nothing either.
        assert_eq!(
            next_plan_capture_level(&plan_capture_outcome_for_error(FetchError::AuthOrAbsent(
                404
            ))),
            None
        );
        assert_eq!(next_plan_capture_level(&PollOutcome::ResetOff(404)), None);
        // 401 ⇒ NO write (D3, inverted from the original reset): a credential
        // failure is non-authoritative for the tenant's policy, so this domain
        // classifies it as `Kept` before it ever reaches the transition.
        assert_eq!(
            next_plan_capture_level(&plan_capture_outcome_for_error(FetchError::AuthOrAbsent(
                401
            ))),
            None
        );
        // An authoritative no-row 2xx ⇒ the domain default, record.
        assert_eq!(
            next_plan_capture_level(&PollOutcome::UpdatedNoRow),
            Some("record".to_string())
        );

        // Unpaired ⇒ skipped quietly, cache untouched.
        assert_eq!(next_plan_capture_level(&PollOutcome::SkippedNoJwt), None);
    }

    #[test]
    fn a_2xx_with_no_level_is_an_answer_of_off_not_an_error() {
        // Coord answering "nothing set" is a real answer whose content is
        // `off` — decoded through the shipping wire type so a field rename
        // cannot keep this passing.
        let decode = |json: &str| -> String {
            let body: FleetPolicyResponse = serde_json::from_str(json).expect("decode");
            normalize_plan_capture_level(body.effective_level.as_deref())
        };
        assert_eq!(decode(r#"{"domain":"plan_capture"}"#), "off");
        assert_eq!(decode(r#"{"effective_level":null}"#), "off");
        assert_eq!(decode(r#"{"effective_level":"record"}"#), "record");
        // The cosmetic cross-domain blocks coord returns for this domain must
        // decode past us untouched and must NOT be read as plan_capture's own.
        assert_eq!(
            decode(
                r#"{"domain":"plan_capture","effective_level":"record",
                    "controls_available":true,
                    "controls":{"min_free_bytes_sessions_host":3221225472},
                    "current_version":7}"#
            ),
            "record"
        );
    }

    #[test]
    fn a_fetch_failure_classifies_the_same_way_for_both_level_domains() {
        // One decision, shared: the two level caches may hold different values
        // but must never disagree about what a 404 means.
        assert_eq!(
            level_outcome_for_error(FetchError::NoJwt),
            PollOutcome::SkippedNoJwt
        );
        assert_eq!(
            level_outcome_for_error(FetchError::AuthOrAbsent(404)),
            PollOutcome::ResetOff(404)
        );
        assert_eq!(
            level_outcome_for_error(FetchError::AuthOrAbsent(401)),
            PollOutcome::ResetOff(401)
        );
        assert_eq!(
            level_outcome_for_error(FetchError::Failed("request: dns".into())),
            PollOutcome::Kept("request: dns".into())
        );
    }

    /// D3, one test per arm, through the SHIPPING classifiers and the SHIPPING
    /// transition — what the loop does, minus the network.
    #[test]
    fn a_no_row_answer_is_record_and_an_explicit_off_row_is_off() {
        let decode = |raw: &str| serde_json::from_str::<FleetPolicyResponse>(raw).unwrap();
        // The no-row arm coord actually answers today (coord#1745).
        let no_row = decode(
            r#"{"domain":"plan_capture","effective_level":"record","resolved_scope":"none"}"#,
        );
        assert_eq!(no_row.resolved_scope.as_deref(), Some("none"));
        assert_eq!(
            plan_capture_outcome_for_body(&no_row),
            PollOutcome::UpdatedNoRow
        );
        assert_eq!(
            next_plan_capture_level(&PollOutcome::UpdatedNoRow),
            Some("record".to_string())
        );
        // Belt-and-braces: a no-row answer is the domain default whatever level
        // string rides beside it — this is what survives a coord whose resolver
        // default is changed back.
        let no_row_off = decode(r#"{"effective_level":"off","resolved_scope":"none"}"#);
        assert_eq!(
            plan_capture_outcome_for_body(&no_row_off),
            PollOutcome::UpdatedNoRow
        );
        // An explicit row is exactly what it says.
        let explicit_off = decode(r#"{"effective_level":"off","resolved_scope":"tenant"}"#);
        assert_eq!(
            plan_capture_outcome_for_body(&explicit_off),
            PollOutcome::Updated("off".into())
        );
        let explicit_record = decode(r#"{"effective_level":"record","resolved_scope":"tenant"}"#);
        assert_eq!(
            plan_capture_outcome_for_body(&explicit_record),
            PollOutcome::Updated("record".into())
        );
        // A coord that predates the field: no scope, the level decides.
        let legacy = decode(r#"{"effective_level":"record"}"#);
        assert_eq!(legacy.resolved_scope, None);
        assert_eq!(
            plan_capture_outcome_for_body(&legacy),
            PollOutcome::Updated("record".into())
        );
    }

    /// THE regression this phase exists to prevent: a 401 after a successful
    /// poll keeps the level exactly where it was — `off` stays `off` (someone
    /// who turned capture off must never have it turn back on because a poll
    /// 401'd) and `record` stays `record` (a runner must not veto the tenant).
    /// A 404 keeps too (it is never coord's no-row answer), and the shared
    /// mapper is untouched.
    #[test]
    fn a_401_or_404_keeps_the_last_good_plan_capture_level_whichever_way_it_points() {
        let pin = pin_plan_capture_level_for_test("off");
        // What the loop does with an outcome, minus the network.
        let apply = |outcome: &PollOutcome| {
            if let Some(next) = next_plan_capture_level(outcome) {
                pin.set(&next);
            }
        };

        let unauthorized = plan_capture_outcome_for_error(FetchError::AuthOrAbsent(401));
        assert!(
            matches!(unauthorized, PollOutcome::Kept(_)),
            "{unauthorized:?}"
        );
        apply(&unauthorized);
        assert_eq!(
            effective_plan_capture_level(),
            "off",
            "off stays off across a 401"
        );

        pin.set("record");
        apply(&unauthorized);
        assert_eq!(
            effective_plan_capture_level(),
            "record",
            "record stays record across a 401"
        );

        // An explicit `off` SURVIVES a 404 — it must never be flipped back to
        // the `record` default by a route that is not mounted.
        pin.set("off");
        let not_found = plan_capture_outcome_for_error(FetchError::AuthOrAbsent(404));
        assert!(matches!(not_found, PollOutcome::Kept(_)), "{not_found:?}");
        apply(&not_found);
        assert_eq!(
            effective_plan_capture_level(),
            "off",
            "off stays off across a 404"
        );

        // The other arms pass straight through to the shared mapper.
        assert_eq!(
            plan_capture_outcome_for_error(FetchError::NoJwt),
            PollOutcome::SkippedNoJwt
        );
        assert_eq!(
            plan_capture_outcome_for_error(FetchError::Failed("request: dns".into())),
            PollOutcome::Kept("request: dns".into())
        );
        // …and the interception domain's mapper still resets on 401.
        assert_eq!(
            level_outcome_for_error(FetchError::AuthOrAbsent(401)),
            PollOutcome::ResetOff(401)
        );
    }

    /// Cold start is the domain default, `record` (operator decision
    /// 2026-09-24), and the scope cache starts UNKNOWN — `None`, never a scope
    /// nobody reported.
    #[test]
    fn cold_start_is_record_with_no_scope_and_the_pin_restores_both() {
        assert_eq!(*new_plan_capture_cache().read().unwrap(), "record");
        // Hold `env_lock` (reentrant, the pin's own hierarchy root) across the
        // pin's whole life AND the post-drop reads. Without it the pin releases
        // the lock on drop, another test's pin can set its own level before the
        // two asserts below run, and the restore reads `off` — measured on
        // runner#2957's Windows leg (`left: "off"`, `right: "record"`), GitHub
        // Actions job 134174089416.
        let _env = crate::test_env::env_lock();
        {
            let pin = pin_plan_capture_level_for_test("off");
            pin.set_scope(Some("tenant"));
            assert_eq!(effective_plan_capture_level(), "off");
            assert_eq!(effective_plan_capture_scope().as_deref(), Some("tenant"));
        }
        assert_eq!(effective_plan_capture_level(), "record");
        assert_eq!(effective_plan_capture_scope(), None);
    }

    /// A held pin implies THIS thread holds the env lock — the hierarchy
    /// property the deadlock fix rests on, asserted directly rather than only
    /// through its absence-of-hang consequence below. And it is released with
    /// the pin, so a pin cannot leak the env lock into the rest of the test.
    #[test]
    fn a_held_pin_holds_the_env_lock_on_this_thread() {
        let before = crate::test_env::env_lock_depth();
        {
            let _pin = pin_plan_capture_level_for_test("off");
            assert!(
                crate::test_env::env_lock_depth() > before,
                "the plan-capture pin must hold `env_lock` for its whole life — it is a CHILD \
                 of the env lock in the test-lock hierarchy, not a sibling"
            );
            // Nesting the other way round on the same thread must not block.
            let _env = crate::test_env::env_lock();
        }
        assert_eq!(crate::test_env::env_lock_depth(), before);
    }

    /// REGRESSION: the pin and `env_lock` taken in OPPOSITE orders on two
    /// threads at once must not deadlock.
    ///
    /// Thread A takes the pin then `env_lock`; thread B takes `env_lock` then
    /// the pin — `plan_library`'s and `terminal` / `agent_runtime`'s orders. On
    /// the pre-fix code (the pin a sibling of `env_lock`) both reach their
    /// first lock, meet at the rendezvous and then wait on each other forever.
    /// With the fix both first acquisitions are the same `ENV_LOCK`, so B
    /// blocks on its first lock, A times out at the rendezvous and finishes,
    /// and B then runs.
    ///
    /// The rendezvous is BOUNDED on purpose. A `std::sync::Barrier` would hang
    /// on the FIXED code too: B can never reach it while A holds `ENV_LOCK`.
    ///
    /// The tight DEADLOCK bound starts only once A HOLDS its first lock. Until
    /// then A may simply be queueing behind other env-locked tests in a loaded
    /// full-suite run — that wait is not a deadlock, so it gets a generous
    /// hang-guard bound instead. After A holds its first lock, its remaining
    /// work only nests on locks it already holds (fixed code) or blocks on B
    /// forever (pre-fix code), so `DEADLOCK_BOUND` separates the two cleanly.
    ///
    /// MUTATION CHECK — run this test ALONE (`-- the_pin_and_env_lock_cannot_deadlock
    /// --exact`-style filter). On the pre-fix code the two deadlocked threads
    /// keep `ENV_LOCK` and the pin forever, so every later env-locked test in
    /// the same binary run would hang behind them rather than fail.
    #[test]
    fn the_pin_and_env_lock_cannot_deadlock_when_taken_in_opposite_orders() {
        use std::sync::mpsc;
        use std::time::Duration;

        const RENDEZVOUS: Duration = Duration::from_secs(2);
        const DEADLOCK_BOUND: Duration = Duration::from_secs(10);
        const QUEUE_BOUND: Duration = Duration::from_secs(300);

        let (a_ready_tx, a_ready_rx) = mpsc::channel::<()>();
        let (b_ready_tx, b_ready_rx) = mpsc::channel::<()>();
        let (a_holds_tx, a_holds_rx) = mpsc::channel::<()>();
        let (a_done_tx, a_done_rx) = mpsc::channel::<()>();
        let (b_done_tx, b_done_rx) = mpsc::channel::<()>();

        let a = std::thread::spawn(move || {
            let pin = pin_plan_capture_level_for_test("off");
            let _ = a_holds_tx.send(());
            let _ = a_ready_tx.send(());
            let _ = b_ready_rx.recv_timeout(RENDEZVOUS);
            let env = crate::test_env::env_lock();
            drop(env);
            drop(pin);
            let _ = a_done_tx.send(());
        });
        let b = std::thread::spawn(move || {
            let env = crate::test_env::env_lock();
            let _ = b_ready_tx.send(());
            let _ = a_ready_rx.recv_timeout(RENDEZVOUS);
            let pin = pin_plan_capture_level_for_test("off");
            drop(pin);
            drop(env);
            let _ = b_done_tx.send(());
        });

        a_holds_rx.recv_timeout(QUEUE_BOUND).expect(
            "thread A never acquired the plan-capture pin within the queueing bound: either \
             another test held `env_lock` / the pin for minutes, or the pin deadlocks INSIDE \
             its own acquisition (e.g. it takes `env_lock` AFTER its mutex instead of before)",
        );
        if a_done_rx.recv_timeout(DEADLOCK_BOUND).is_err() {
            panic!(
                "DEADLOCK: the plan-capture pin and `env_lock` taken in opposite orders on two \
                 threads — thread A held its first lock and could not finish within \
                 {DEADLOCK_BOUND:?}. The pin must acquire `crate::test_env::env_lock()` BEFORE \
                 its own mutex — see `PlanCaptureLevelPin`."
            );
        }
        b_done_rx
            .recv_timeout(QUEUE_BOUND)
            .expect("thread B (env_lock then pin) did not finish once A released its locks");
        a.join().expect("pin-then-env thread");
        b.join().expect("env-then-pin thread");
    }

    #[test]
    fn a_poisoned_plan_capture_lock_reads_the_domain_default() {
        // A poisoned lock carries no tenant answer, so it reads the domain
        // default `record` — not panic, and not whatever stale value it held.
        // Seeded with `off` so the default is distinguishable from the stale
        // value. Exercised through the SHIPPING reader against a throwaway
        // lock, so the shared global is not disturbed.
        let lock = RwLock::new(PLAN_CAPTURE_UNRECOGNISED_LEVEL.to_string());
        assert_eq!(read_plan_capture_level(&lock), "off");

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lock.write().unwrap();
            panic!("poison the lock");
        }));
        assert!(lock.is_poisoned(), "the lock must actually be poisoned");
        assert_eq!(read_plan_capture_level(&lock), "record");
    }

    /// The write paths need BOTH the level and an authoritative answer; the
    /// prompt clause needs only the level. Cold start: level `record`, writes
    /// held.
    #[test]
    fn plan_capture_writes_wait_for_an_authoritative_answer() {
        use CaptureVerdict::{Closed, Open, Unanswered};
        // Every verdict, through the SHIPPING pure mapping.
        assert_eq!(
            plan_capture_verdict_from(false, "record"),
            Unanswered,
            "cold start"
        );
        assert_eq!(plan_capture_verdict_from(false, "off"), Unanswered);
        assert_eq!(plan_capture_verdict_from(true, "record"), Open);
        assert_eq!(
            plan_capture_verdict_from(true, "off"),
            Closed,
            "explicit off"
        );
        assert_eq!(plan_capture_verdict_from(true, "garbage"), Closed);

        // …and through the shipping reader over the real globals.
        let pin = pin_plan_capture_level_for_test("record");
        assert!(plan_capture_answered(), "a pinned level is an answer");
        assert_eq!(plan_capture_verdict(), Open);
        pin.set("off");
        assert_eq!(plan_capture_verdict(), Closed);
        pin.set("record");
        pin.set_unanswered();
        assert!(!plan_capture_answered());
        assert_eq!(plan_capture_verdict(), Unanswered);
        assert_eq!(effective_plan_capture_level(), "record");
        drop(pin);
        assert!(!plan_capture_answered(), "the pin restores the cold state");
        assert_eq!(effective_plan_capture_level(), "record");
    }

    /// Only a 2xx marks the process answered — every other arm leaves the
    /// write paths held.
    #[test]
    fn only_a_2xx_is_an_authoritative_plan_capture_answer() {
        assert!(is_authoritative_plan_capture_answer(&PollOutcome::Updated(
            "off".into()
        )));
        assert!(is_authoritative_plan_capture_answer(&PollOutcome::Updated(
            "record".into()
        )));
        assert!(is_authoritative_plan_capture_answer(
            &PollOutcome::UpdatedNoRow
        ));
        assert!(!is_authoritative_plan_capture_answer(
            &PollOutcome::SkippedNoJwt
        ));
        assert!(!is_authoritative_plan_capture_answer(
            &PollOutcome::ResetOff(404)
        ));
        assert!(!is_authoritative_plan_capture_answer(&PollOutcome::Kept(
            "request: timeout".into()
        )));
        // …including the 401/404 this domain classifies as kept.
        for status in [401u16, 404] {
            assert!(!is_authoritative_plan_capture_answer(
                &plan_capture_outcome_for_error(FetchError::AuthOrAbsent(status))
            ));
        }
    }

    /// The WRITE-path reader falls back to `off` on a poisoned lock, unlike the
    /// clause reader: a poisoned lock after an explicit `off` must not reopen
    /// writes.
    #[test]
    fn a_poisoned_lock_never_reopens_the_write_path() {
        let lock = RwLock::new(PLAN_CAPTURE_UNRECOGNISED_LEVEL.to_string());
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lock.write().unwrap();
            panic!("poison the lock");
        }));
        assert!(lock.is_poisoned());
        assert_eq!(read_write_path_level(&lock), "off");
        assert_eq!(read_plan_capture_level(&lock), "record");
        assert_eq!(
            plan_capture_verdict_from(true, &read_write_path_level(&lock)),
            CaptureVerdict::Closed
        );
    }

    /// Replays a tick sequence through the SHIPPING edge-trigger + key and
    /// counts the log lines it would emit.
    fn logged_lines(ticks: &[PollOutcome]) -> usize {
        let mut last: Option<String> = None;
        let mut lines = 0;
        for outcome in ticks {
            let key = plan_capture_log_key(outcome);
            if is_new_outcome(last.as_ref(), &key) {
                lines += 1;
                last = Some(key);
            }
        }
        lines
    }

    #[test]
    fn degradation_is_logged_once_per_transition_not_once_per_tick() {
        // Five ticks, two states: unpaired ×3 then a kept 404 ×2 ⇒ two lines.
        // Built through the SHIPPING classifier, so these are the outcomes
        // the loop actually sees (a 404 is `Kept` for this domain).
        let not_found = || plan_capture_outcome_for_error(FetchError::AuthOrAbsent(404));
        assert_eq!(
            logged_lines(&[
                PollOutcome::SkippedNoJwt,
                PollOutcome::SkippedNoJwt,
                PollOutcome::SkippedNoJwt,
                not_found(),
                not_found(),
            ]),
            2,
            "one line per transition, not one per tick"
        );

        // THE ARM A WHOLE-VALUE COMPARISON GETS WRONG. A sustained network
        // failure whose message varies tick to tick (reqwest embeds the DNS
        // detail, the OS error number, the ephemeral port) is a different
        // `Kept(String)` every time — so comparing outcomes by equality would
        // log every 45s under exactly the sustained-failure conditions the
        // once-per-transition rule exists to keep quiet.
        assert_eq!(
            logged_lines(&[
                PollOutcome::Kept("request: dns error 11001".into()),
                PollOutcome::Kept("request: connect os error 10060".into()),
                PollOutcome::Kept("request: connect 127.0.0.1:51922 refused".into()),
            ]),
            1,
            "a sustained failure with varying detail is ONE degradation, not three"
        );

        // …but the things an operator must see still open a new line: a level
        // change, and a different status.
        assert_eq!(
            logged_lines(&[
                PollOutcome::Updated("off".into()),
                PollOutcome::Updated("off".into()),
                PollOutcome::Updated("record".into()),
                PollOutcome::Updated("record".into()),
                PollOutcome::Updated("off".into()),
            ]),
            3
        );
        // A 404 and a 401 are both kept failures for this domain — one
        // sustained degradation, not two.
        assert_eq!(
            logged_lines(&[
                not_found(),
                plan_capture_outcome_for_error(FetchError::AuthOrAbsent(401)),
            ]),
            1
        );
        // Recovering out of a failure into a level is a transition too.
        assert_eq!(
            logged_lines(&[
                PollOutcome::Kept("request: timeout".into()),
                PollOutcome::Updated("record".into()),
            ]),
            2
        );
        // A no-row answer is its own key: an operator writing an explicit row
        // (no-row → explicit record) is a transition worth one line, and a
        // steady no-row is not one per tick.
        assert_eq!(
            logged_lines(&[
                PollOutcome::UpdatedNoRow,
                PollOutcome::UpdatedNoRow,
                PollOutcome::Updated("record".into()),
            ]),
            2
        );

        // `None` (nothing logged yet) is always a transition.
        assert!(is_new_outcome(None::<&String>, &"skipped".to_string()));
    }

    // =======================================================================
    // Cache #4 — the session-briefing documents (plan
    // 2026-08-20-runner-session-briefing-versioned-and-operator-editable)
    // =======================================================================

    /// The `(kind, name)` contract with coord. Constants on both sides, so a
    /// rename has to be a two-repo change rather than a silent 404.
    #[test]
    fn the_briefing_document_contract_is_three_fixed_names() {
        assert_eq!(BRIEFING_KIND, "session_briefing");
        assert_eq!(BRIEFING_RUNNER_SESSION, "runner-session");
        assert_eq!(BRIEFING_PLAN_CAPTURE_CLAUSE, "plan-capture-clause");
        assert_eq!(BRIEFING_AI_SESSION_RULES, "ai-session-rules");
        assert_eq!(BRIEFING_NAMES.len(), 3);
        for name in BRIEFING_NAMES {
            assert!(!name.is_empty());
        }
    }

    /// Both URL builders name the AGENT door. The operator sibling
    /// `/coord/prompt-documents/*` 403s a device JWT, so building it would make
    /// the fetch fail exactly when it is needed.
    #[test]
    fn the_briefing_urls_name_the_agent_door() {
        let list = briefing_list_url("https://coord.example.com/");
        assert_eq!(
            list,
            "https://coord.example.com/coord/agent-prompt-documents?kind=session_briefing"
        );
        let one = briefing_url("https://coord.example.com", BRIEFING_RUNNER_SESSION);
        assert_eq!(
            one,
            "https://coord.example.com/coord/agent-prompt-documents/session_briefing/runner-session"
        );
        // The full-segment negative: `agent-prompt-documents` CONTAINS
        // `prompt-documents`, so match the whole path.
        for url in [&list, &one] {
            assert!(!url.contains("/coord/prompt-documents"), "{url}");
        }
    }

    /// The list decode keeps only the three names this runner renders. Extra
    /// rows an operator creates under this kind are INERT by construction — the
    /// web create dialog will happily let them make one.
    #[test]
    fn the_list_decode_keeps_only_the_three_known_names() {
        let body = serde_json::json!({"documents": [
            {"name": "runner-session", "current_version": 7},
            {"name": "plan-capture-clause", "current_version": 3},
            {"name": "somebodys-fourth-row", "current_version": 1},
        ]});
        let versions = briefing_versions_from(&body);
        assert_eq!(versions.len(), 2);
        assert_eq!(versions.get("runner-session"), Some(&7));
        assert_eq!(versions.get("plan-capture-clause"), Some(&3));
        assert_eq!(versions.get("somebodys-fourth-row"), None);
    }

    /// …and tolerates a bare top-level array, the shape `prompt_library` also
    /// accepts.
    #[test]
    fn the_list_decode_tolerates_a_bare_array() {
        let body = serde_json::json!([{"name": "ai-session-rules", "current_version": 2}]);
        assert_eq!(
            briefing_versions_from(&body).get("ai-session-rules"),
            Some(&2)
        );
    }

    /// The single-document decode reads both envelope shapes, and an EMPTY body
    /// is not a document. An empty prompt would otherwise silently replace a
    /// working briefing with nothing.
    #[test]
    fn the_body_decode_reads_both_envelopes_and_refuses_an_empty_body() {
        let flat = serde_json::json!({"body": "hello", "current_version": 9});
        assert_eq!(briefing_body_from(&flat), Some(("hello".to_string(), 9)));

        let enveloped = serde_json::json!({"document": {"body": "hi", "current_version": 4}});
        assert_eq!(briefing_body_from(&enveloped), Some(("hi".to_string(), 4)));

        assert_eq!(
            briefing_body_from(&serde_json::json!({"body": "  \n "})),
            None
        );
        assert_eq!(briefing_body_from(&serde_json::json!({})), None);
    }

    /// The edge-trigger key collapses a REPEATED failure to one line — the
    /// formatted error varies tick to tick (a DNS detail, an ephemeral port),
    /// which would otherwise turn "logged once" into a line per 45s under
    /// exactly the sustained-failure conditions the rule exists for.
    #[test]
    fn a_repeated_list_failure_collapses_to_one_log_key() {
        let a = BriefingListOutcome::Kept("dns error 11001".to_string());
        let b = BriefingListOutcome::Kept("os error 10060".to_string());
        assert_eq!(briefing_list_log_key(&a), briefing_list_log_key(&b));
        // …while a changed STATUS still opens a new one.
        assert_ne!(
            briefing_list_log_key(&a),
            briefing_list_log_key(&BriefingListOutcome::Reset(404))
        );
        assert_ne!(
            briefing_list_log_key(&BriefingListOutcome::Reset(401)),
            briefing_list_log_key(&BriefingListOutcome::Reset(404))
        );
    }

    /// A changed VERSION opens a new log line — that is the transition an
    /// operator needs to see.
    #[test]
    fn a_changed_version_is_a_new_list_log_key() {
        let one = BriefingListOutcome::Updated {
            versions: [("runner-session".to_string(), 7)].into_iter().collect(),
            etag: None,
        };
        let two = BriefingListOutcome::Updated {
            versions: [("runner-session".to_string(), 8)].into_iter().collect(),
            etag: None,
        };
        assert_ne!(briefing_list_log_key(&one), briefing_list_log_key(&two));
    }

    /// `log_briefing_once` is the edge trigger itself: same key ⇒ silent, new
    /// key ⇒ emitted, and the slots are independent so one document's steady
    /// state cannot suppress another's transition.
    #[test]
    fn the_log_edge_trigger_is_per_slot() {
        let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        log_briefing_once(&mut seen, "list", "kept", "x".to_string(), false);
        assert_eq!(seen.get("list").map(String::as_str), Some("kept"));
        log_briefing_once(
            &mut seen,
            "runner-session",
            "updated:v1",
            "y".to_string(),
            false,
        );
        assert_eq!(seen.len(), 2);
        // Same key on an existing slot leaves it untouched.
        log_briefing_once(&mut seen, "list", "kept", "z".to_string(), false);
        assert_eq!(seen.get("list").map(String::as_str), Some("kept"));
    }

    /// The cache's fail-safe RESTING value is EMPTY, i.e. every render falls
    /// back to the compiled-in builtin. This is the arm that runs on every
    /// runner until coord's half of the plan ships.
    #[test]
    fn the_briefing_cache_rests_empty() {
        let _pin = pin_plan_capture_level_for_test("off");
        for name in BRIEFING_NAMES {
            assert_eq!(cached_briefing(name), None);
        }
    }

    /// STORE ⇒ readable and labelled `coord`. DROP ⇒ gone, so the builtin
    /// renders. Both drive the SHIPPING cache-effect functions, not a copy.
    #[test]
    fn store_then_drop_round_trips_the_cache() {
        let _pin = pin_plan_capture_level_for_test("off");

        store_briefing(BRIEFING_RUNNER_SESSION, "body".to_string(), 7);
        let doc = cached_briefing(BRIEFING_RUNNER_SESSION).expect("stored");
        assert_eq!(doc.body, "body");
        assert_eq!(doc.version, 7);
        assert_eq!(doc.provenance, BriefingProvenance::Coord);
        assert!(!doc.fetched_at.is_empty());

        assert!(drop_briefing(BRIEFING_RUNNER_SESSION));
        assert_eq!(cached_briefing(BRIEFING_RUNNER_SESSION), None);
        // Dropping an absent document is not a content change.
        assert!(!drop_briefing(BRIEFING_RUNNER_SESSION));
    }

    /// A 304 on the LIST confirms every cached body: a disk-restored entry
    /// GRADUATES from `cached` to `coord` (a persisted change), while an
    /// already-confirmed one is merely re-stamped (not a persisted change, so
    /// the store is not rewritten every 45s forever).
    #[test]
    fn confirming_promotes_a_disk_restored_body_exactly_once() {
        let pin = pin_plan_capture_level_for_test("off");
        pin.set_briefing(
            BRIEFING_RUNNER_SESSION,
            briefing_for_test("restored", 4, BriefingProvenance::Cached),
        );

        assert!(
            confirm_all_briefings(),
            "the graduation is a content change"
        );
        assert_eq!(
            cached_briefing(BRIEFING_RUNNER_SESSION).unwrap().provenance,
            BriefingProvenance::Coord
        );
        assert!(
            !confirm_all_briefings(),
            "a re-confirmation must not rewrite the store"
        );
    }

    /// A 401/403/404 on the LIST drops every cached body AND the list
    /// validator, so the next 2xx re-fetches rather than replaying a stale
    /// `If-None-Match` against a set the runner no longer holds.
    #[test]
    fn a_list_reset_clears_every_body_and_the_validator() {
        let pin = pin_plan_capture_level_for_test("off");
        pin.set_briefing(
            BRIEFING_RUNNER_SESSION,
            briefing_for_test("a", 1, BriefingProvenance::Coord),
        );
        pin.set_briefing(
            BRIEFING_AI_SESSION_RULES,
            briefing_for_test("b", 2, BriefingProvenance::Coord),
        );
        set_briefing_list_etag(Some("\"abc\"".to_string()));

        assert!(clear_all_briefings());
        for name in BRIEFING_NAMES {
            assert_eq!(cached_briefing(name), None);
        }
        assert_eq!(briefing_list_etag(), None);
    }

    /// The anti-wedge rule. A tick that could not settle every body keeps NO
    /// validator, so the next tick gets a 200 it can retry from rather than a
    /// 304 that would confirm a cache still missing a document.
    #[test]
    fn an_unsettled_tick_keeps_no_list_validator() {
        assert_eq!(
            next_list_etag(true, Some("\"abc\"")),
            Some("\"abc\"".to_string())
        );
        assert_eq!(next_list_etag(false, Some("\"abc\"")), None);
        // A coord that serves no ETag at all simply never gets a conditional
        // request — that is a missing optimisation, not a wedge.
        assert_eq!(next_list_etag(true, None), None);
    }

    /// 401 is a CREDENTIAL statement, 403/404 are DOCUMENT statements. Folding
    /// 401 into the reset arm would let an expired device JWT — which the
    /// pre-fetch token check cannot detect, since it only proves a bearer
    /// EXISTS — drop every cached body and rewrite the on-disk store empty.
    #[test]
    fn a_401_is_a_stale_credential_not_an_absent_document() {
        let code = |c: u16| reqwest::StatusCode::from_u16(c).unwrap();
        assert!(is_stale_credential(code(401)));
        assert!(!is_absent_or_forbidden(code(401)));
        for c in [403u16, 404] {
            assert!(is_absent_or_forbidden(code(c)));
            assert!(!is_stale_credential(code(c)));
        }
        for c in [200u16, 304, 429, 500, 503] {
            assert!(!is_absent_or_forbidden(code(c)));
            assert!(!is_stale_credential(code(c)));
        }
    }

    /// The restore rules: unknown names dropped, and a file CLAIMING `coord`
    /// force-relabelled to `cached`. A hand-edited store must not be able to
    /// buy a body a provenance label it has not earned in this process.
    #[test]
    fn the_restore_drops_unknown_names_and_never_trusts_a_claimed_provenance() {
        let raw = r#"{
            "runner-session": {"body": "a", "version": 7, "provenance": "coord"},
            "somebodys-fourth-row": {"body": "b", "version": 1}
        }"#;
        let restored = restore_briefings_from_str(raw);
        assert_eq!(restored.len(), 1, "unknown names must be dropped");
        let doc = restored.get("runner-session").expect("present");
        assert_eq!(doc.version, 7);
        assert_eq!(
            doc.provenance,
            BriefingProvenance::Cached,
            "a claimed `coord` must be force-relabelled"
        );
    }

    /// The briefing rows of [`dial_snapshot`], which nothing exercised.
    ///
    /// `config_report_cmd` already renders a `None` version as `v?` and an
    /// empty stamp as `UNKNOWN`. The stamp arm was reachable; the version arm
    /// was not, because a PRESENT document mapped to `Some(doc.version)`
    /// unconditionally — so a document the runner holds at the UNKNOWN version
    /// `0` was reported to the operator as `runner-session=v0`, a generation
    /// number it does not have. Same rule as the version gate in this module
    /// and as `session_briefing::Provenance`.
    #[test]
    fn the_briefing_dial_reports_an_unknown_version_as_absent() {
        let pin = pin_plan_capture_level_for_test("off");

        pin.set_briefing(
            BRIEFING_RUNNER_SESSION,
            briefing_for_test("body", 7, BriefingProvenance::Coord),
        );
        let mut zero = briefing_for_test("body", 0, BriefingProvenance::Cached);
        zero.fetched_at = String::new();
        pin.set_briefing(BRIEFING_PLAN_CAPTURE_CLAUSE, zero);

        let dial = dial_snapshot();
        let row = |name: &str| {
            dial.briefings
                .iter()
                .find(|b| b.name == name)
                .expect("every BRIEFING_NAMES entry has a row")
        };

        let known = row(BRIEFING_RUNNER_SESSION);
        assert!(known.present);
        assert_eq!(known.version, Some(7));
        assert_eq!(known.provenance, Some("coord"));
        assert_eq!(
            known.fetched_at.as_deref(),
            Some("2026-08-20T00:00:00+00:00")
        );

        // PRESENT with an UNKNOWN version — the two are independent facts, and
        // reporting the document as absent would be the opposite lie.
        let unknown = row(BRIEFING_PLAN_CAPTURE_CLAUSE);
        assert!(unknown.present);
        assert_eq!(unknown.version, None);
        assert_eq!(unknown.fetched_at, None);
        assert_eq!(unknown.provenance, Some("cached"));

        // A name with nothing cached still gets a row, marked absent.
        let missing = row(BRIEFING_AI_SESSION_RULES);
        assert!(!missing.present);
        assert_eq!(missing.version, None);
        assert_eq!(missing.provenance, None);
    }

    /// **The briefing store's READ path creates nothing** — driven against a
    /// root the test owns, so the real [`load_persisted_briefings_from`] body
    /// runs rather than the `#[cfg(test)]` twin of [`initial_briefing_cache`].
    ///
    /// This is the half that used to be untestable. `briefing_store_path` went
    /// through `settings`' ensuring resolver, and every door into
    /// [`briefing_cache`] is a READ: `config_report`'s layer 11 reaches it via
    /// `dial_snapshot` → `briefing_snapshot`, and its env-generation section
    /// reaches it a second way via `pty_child_command` →
    /// `terminal::runner_context` → [`cached_briefing`]. Whichever gets there
    /// first initialises the `OnceLock`, both before the report stats the
    /// directory — so a typo'd `QONTINUI_CONFIG_DIR` was CREATED by the
    /// diagnostic and then reported as present.
    #[test]
    fn the_briefing_store_read_path_creates_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // (1) An absent store under an absent parent is "first boot", and
        // neither is brought into existence by asking for it.
        let typo = tmp.path().join("qonitnui-typo");
        let absent = typo.join(BRIEFING_STORE_FILE);
        assert!(!typo.exists(), "fixture precondition");
        assert!(
            load_persisted_briefings_from(&absent).is_empty(),
            "an absent store is first boot"
        );
        assert!(
            !typo.exists(),
            "reading the store must not materialize the config directory"
        );
        assert!(!absent.exists(), "nor the store file");

        // (2) A REAL store under a root the test owns restores — so (1) is a
        // statement about non-creation, not about the reader being inert.
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).expect("mkdir");
        let store = real.join(BRIEFING_STORE_FILE);
        std::fs::write(
            &store,
            br#"{"runner-session":{"body":"restored","version":3,"provenance":"coord"}}"#,
        )
        .expect("write store");
        let restored = load_persisted_briefings_from(&store);
        let doc = restored.get("runner-session").expect("restored");
        assert_eq!(doc.body, "restored");
        assert_eq!(doc.version, 3);
        assert_eq!(doc.provenance, BriefingProvenance::Cached);
    }

    /// …and the path RESOLUTION itself goes through the non-creating resolver —
    /// asserted BOTH on the source and on the behaviour, because neither half
    /// is sufficient alone.
    ///
    /// The behavioural test above owns its path, so it cannot see which
    /// resolver [`briefing_store_path`] picks — and that choice IS the defect:
    /// the two resolvers return the same `PathBuf` and differ only in a side
    /// effect, which no equality assertion over the RETURN VALUE can
    /// distinguish. So part (1) asserts on the source of the resolution, the way
    /// `agent_worktree::census` and `ci_node::services` already assert source
    /// invariants in this crate. Restore the ensuring call and it fails.
    ///
    /// But a source invariant bans a SPELLING, not a behaviour, and this body
    /// reintroduces the whole defect while satisfying every needle in part (1):
    ///
    /// ```ignore
    /// let (dir, _) = crate::settings::resolve_config_dir().ok()?;
    /// std::fs::create_dir_all(&dir).ok();
    /// Some(dir.join(BRIEFING_STORE_FILE))
    /// ```
    ///
    /// So part (2) drives the real function against a config dir the test owns
    /// and asserts the directory is still absent afterwards — the property
    /// itself, immune to how the creation is spelled. `create_dir_all` is added
    /// to the banned needles as well, but as belt-and-braces behind the
    /// behavioural check, not in place of it.
    ///
    /// Part (2) holds `env_lock` for its whole body, which is what makes the
    /// `set_var("QONTINUI_CONFIG_DIR", …)` safe: the flake class this test's
    /// previous round avoided (cf.
    /// `agent_runtime::…::coord_ws_url_resolves_on_hosted_tier_with_no_profile_coord_url`)
    /// comes from reading or writing a process-global variable WITHOUT the lock,
    /// not from touching it at all. `EnvVarRestore` puts the variable back on
    /// the panic path too.
    #[test]
    fn briefing_store_path_resolves_the_config_dir_without_creating_it() {
        // ---- (1) the SOURCE invariant: which resolver the body names -------
        const SRC: &str = include_str!("fleet_policy_poller.rs");
        let body: Vec<&str> = SRC
            .lines()
            .skip_while(|l| !l.contains("fn briefing_store_path()"))
            .skip(1)
            .take_while(|l| !l.starts_with('}'))
            .collect();
        assert!(
            !body.is_empty(),
            "briefing_store_path not found — re-derive this test against the renamed function"
        );
        let body = body.join("\n");
        assert!(
            body.contains("settings::resolve_config_dir()"),
            "the store path must resolve through the NON-creating resolver, got:\n{body}"
        );
        for banned in [
            // Split so these needles are not the thing they find.
            concat!("settings::get_", "config_dir"),
            concat!("create_dir", "_all"),
        ] {
            assert!(
                !body.contains(banned),
                "{banned} creates the config directory, and every caller of this function is a \
                 read — see its docs. Got:\n{body}"
            );
        }

        // ---- (2) the BEHAVIOURAL invariant: nothing is created -------------
        // Held for the whole of part (2): `QONTINUI_CONFIG_DIR` is
        // process-global, and this is the only safe way to point the REAL
        // resolver at a directory the test owns.
        let _env = crate::test_env::env_lock();
        let _restore = crate::test_env::EnvVarRestore::capture(&["QONTINUI_CONFIG_DIR"]);

        let tmp = tempfile::tempdir().expect("tempdir");
        let typo = tmp.path().join("qonitnui-typo");
        assert!(!typo.exists(), "fixture precondition");
        std::env::set_var("QONTINUI_CONFIG_DIR", &typo);

        // The join is the on-disk contract, asserted as a LITERAL — and now as
        // a WHOLE path, because the lock above makes the directory half stable
        // for the duration of this body.
        assert_eq!(BRIEFING_STORE_FILE, "session-briefing.cache.json");
        let path = briefing_store_path().expect("an env override always resolves");
        assert_eq!(path, typo.join("session-briefing.cache.json"));
        assert!(
            !typo.exists(),
            "asking WHERE the briefing store lives must not create the config directory — that \
             is the fault `config_report` opens to explain, and creating it destroys the evidence"
        );
        assert!(!path.exists(), "nor the store file itself");
    }

    /// A corrupt store is logged and ignored — never a panic, never a partial.
    #[test]
    fn a_corrupt_store_restores_empty_rather_than_panicking() {
        assert!(restore_briefings_from_str("{ not json").is_empty());
        assert!(restore_briefings_from_str("").is_empty());
    }

    /// The persisted store round-trips through serde with every field
    /// defaulted, so a file written by another build restores rather than
    /// failing the whole load.
    #[test]
    fn a_partial_persisted_document_still_decodes() {
        let raw = r#"{"runner-session":{"body":"hi"}}"#;
        let loaded: std::collections::HashMap<String, BriefingDocument> =
            serde_json::from_str(raw).expect("a partial store must decode");
        let doc = loaded.get("runner-session").expect("present");
        assert_eq!(doc.body, "hi");
        assert_eq!(doc.version, 0);
        assert_eq!(doc.fetched_at, "");
        // A restored document is `cached` by default — it has NOT been checked
        // against coord in this process.
        assert_eq!(doc.provenance, BriefingProvenance::Cached);
    }

    // -----------------------------------------------------------------------
    // Cache #6 — the permission auto-accept dial
    // -----------------------------------------------------------------------

    #[test]
    fn permission_auto_accept_domain_and_words_are_pinned() {
        // The domain string is the wire contract with coord's Phase 1 default
        // and the qontinui-web panel's PUT.
        assert_eq!(PERMISSION_AUTO_ACCEPT_DOMAIN, "permission_auto_accept");
        assert_eq!(PERMISSION_AUTO_ACCEPT_ON, "on");
        assert_eq!(PERMISSION_AUTO_ACCEPT_OFF, "off");
    }

    #[test]
    fn permission_auto_accept_levels_normalize_to_on_off_or_unrecognised() {
        for (raw, want) in [
            (Some("on"), "on"),
            (Some(" ON "), "on"),
            (Some("off"), "off"),
            (Some("Off"), "off"),
            (Some(""), ""),
            (Some("record"), ""),
            (Some("gate"), ""),
            (Some("true"), ""),
            (None, ""),
        ] {
            assert_eq!(normalize_permission_auto_accept_level(raw), want, "{raw:?}");
        }
    }

    /// Coord owns the default: a no-row answer is taken at coord's own level,
    /// never rewritten to a runner default. A pre-Phase-1 coord answers `off`
    /// there, and the runner stays off.
    #[test]
    fn permission_auto_accept_takes_coords_level_on_every_2xx_including_no_row() {
        let decode = |raw: &str| serde_json::from_str::<FleetPolicyResponse>(raw).unwrap();
        for (raw, want, scope) in [
            (
                r#"{"domain":"permission_auto_accept","effective_level":"on","resolved_scope":"none"}"#,
                "on",
                Some("none"),
            ),
            // TODAY's coord (before the plan's Phase 1): the unknown-domain
            // default, `off` from no row.
            (
                r#"{"effective_level":"off","resolved_scope":"none","default_source":"product"}"#,
                "off",
                Some("none"),
            ),
            (
                r#"{"effective_level":"off","resolved_scope":" tenant "}"#,
                "off",
                Some("tenant"),
            ),
            (
                r#"{"effective_level":"on","resolved_scope":"repo"}"#,
                "on",
                Some("repo"),
            ),
            (r#"{"resolved_scope":"tenant"}"#, "", Some("tenant")),
            (r#"{"effective_level":"off"}"#, "off", None),
            (
                r#"{"effective_level":"off","resolved_scope":""}"#,
                "off",
                None,
            ),
        ] {
            let tenant = Some(uuid::Uuid::from_u128(0xA1));
            let poll = permission_auto_accept_poll_for_body(&decode(raw), tenant);
            assert_eq!(poll.tenant, tenant, "the answering tenant rides the poll");
            assert_eq!(
                poll.outcome,
                PollOutcome::Updated(want.to_string()),
                "{raw}"
            );
            assert_eq!(poll.resolved_scope.as_deref(), scope, "{raw}");
            assert!(is_authoritative_permission_auto_accept_answer(
                &poll.outcome
            ));
            assert_eq!(
                next_permission_auto_accept_level(&poll.outcome),
                Some(want.to_string())
            );
        }
    }

    #[test]
    fn permission_auto_accept_401_404_and_failures_keep_last_good_and_answer_nothing() {
        for err in [
            FetchError::AuthOrAbsent(401),
            FetchError::AuthOrAbsent(404),
            FetchError::Failed("request: dns".into()),
        ] {
            let outcome = permission_auto_accept_outcome_for_error(err);
            assert!(matches!(outcome, PollOutcome::Kept(_)), "{outcome:?}");
            assert!(!is_authoritative_permission_auto_accept_answer(&outcome));
            assert_eq!(next_permission_auto_accept_level(&outcome), None);
        }
        let skipped = permission_auto_accept_outcome_for_error(FetchError::NoJwt);
        assert_eq!(skipped, PollOutcome::SkippedNoJwt);
        assert!(!is_authoritative_permission_auto_accept_answer(&skipped));
        assert_eq!(next_permission_auto_accept_level(&skipped), None);
    }

    /// The shipping apply path, in ONE write per poll: unanswered before the
    /// first 2xx; a 2xx sets level, scope, answer time and answering tenant
    /// together; a 401/404 after an explicit `off` moves none of them.
    #[test]
    fn permission_auto_accept_apply_path_is_answered_only_by_a_2xx() {
        let _pin = pin_permission_auto_accept_for_test();
        let tenant_a = Some(uuid::Uuid::from_u128(0xA1));
        let failed = |err| PermissionAutoAcceptPoll {
            outcome: permission_auto_accept_outcome_for_error(err),
            resolved_scope: None,
            tenant: None,
        };
        let answered = |level: &str, scope: &str| PermissionAutoAcceptPoll {
            outcome: PollOutcome::Updated(level.to_string()),
            resolved_scope: Some(scope.to_string()),
            tenant: tenant_a,
        };
        let t0 = chrono::Utc::now();
        assert_eq!(
            permission_auto_accept_dial(),
            PermissionAutoAcceptDial::default()
        );

        apply_permission_auto_accept_poll(&failed(FetchError::AuthOrAbsent(401)), t0);
        assert_eq!(
            permission_auto_accept_dial(),
            PermissionAutoAcceptDial::default()
        );

        apply_permission_auto_accept_poll(&answered("off", "tenant"), t0);
        let want_off = PermissionAutoAcceptDial {
            answered: true,
            level: "off".to_string(),
            resolved_scope: Some("tenant".to_string()),
            answered_at: Some(t0),
            tenant: tenant_a,
        };
        assert_eq!(permission_auto_accept_dial(), want_off);

        let t1 = t0 + chrono::Duration::minutes(5);
        apply_permission_auto_accept_poll(&failed(FetchError::AuthOrAbsent(404)), t1);
        assert_eq!(
            permission_auto_accept_dial(),
            want_off,
            "a 404 keeps the explicit off, its scope, tenant AND its answer time"
        );

        apply_permission_auto_accept_poll(&answered("on", "none"), t1);
        let d = permission_auto_accept_dial();
        assert_eq!((d.answered, d.level.as_str()), (true, "on"));
        assert_eq!(d.resolved_scope.as_deref(), Some("none"));
        assert_eq!(
            d.answered_at,
            Some(t1),
            "each 2xx refreshes the answer time"
        );
    }

    #[test]
    fn the_permission_auto_accept_poll_runs_inside_the_poller_loop() {
        let src = include_str!("fleet_policy_poller.rs");
        let body = src
            .split_once("async fn poller_loop(")
            .unwrap()
            .1
            .split_once("\nasync fn fetch_fleet_policy(")
            .unwrap()
            .0;
        assert!(body.contains("poll_permission_auto_accept_once().await"));
        assert!(body.contains("apply_permission_auto_accept_poll(&permission_auto_accept_poll"));
    }

    // -----------------------------------------------------------------------
    // Cache #5 — the fleet account-selection mode
    // -----------------------------------------------------------------------

    #[test]
    fn account_selection_domain_is_pinned() {
        // The domain string is the wire contract with the operator's PUT — a
        // rename here silently detaches every runner from the fleet value.
        assert_eq!(ACCOUNT_SELECTION_DOMAIN, "account_selection_mode");
    }

    /// Calls the SHIPPING init: a runner that has never reached coord must
    /// hold NO fleet opinion, never a default mode it would force-apply.
    #[test]
    fn fresh_account_selection_cache_holds_no_fleet_opinion() {
        let fresh = new_account_selection_cache();
        assert_eq!(*fresh.read().unwrap(), None);
    }

    #[test]
    fn only_the_wire_spellings_name_a_fleet_mode() {
        use AccountSelectionMode::*;
        for mode in AccountSelectionMode::ALL {
            assert_eq!(
                normalize_account_selection_level(Some(mode.as_str())),
                Some(mode)
            );
        }
        assert_eq!(
            normalize_account_selection_level(Some(" Alternating_Handoff ")),
            Some(AlternatingHandoff)
        );
        assert_eq!(
            normalize_account_selection_level(Some("manual")),
            Some(Manual)
        );
        assert_eq!(
            normalize_account_selection_level(Some("least_usage")),
            Some(LeastUsage)
        );
        assert_eq!(
            normalize_account_selection_level(Some("highest_expected_usage")),
            Some(HighestExpectedUsage)
        );
        // Trimmed and ASCII-case-insensitive, like plan capture.
        assert_eq!(
            normalize_account_selection_level(Some("  Highest_Expected_Usage ")),
            Some(HighestExpectedUsage)
        );
        assert_eq!(
            normalize_account_selection_level(Some("LEAST_USAGE")),
            Some(LeastUsage)
        );
        // Coord's no-row fallback for an unlisted domain, other domains'
        // vocabularies, typos and blanks are all "no opinion".
        for raw in [
            "off",
            "record",
            "gate",
            "least-usage",
            "leastusage",
            "highest_expected",
            "",
            "   ",
        ] {
            assert_eq!(
                normalize_account_selection_level(Some(raw)),
                None,
                "{raw:?}"
            );
        }
        assert_eq!(normalize_account_selection_level(None), None);
    }

    #[test]
    fn account_selection_fail_safe_contract_holds_on_every_arm() {
        // A named mode is written.
        assert_eq!(
            next_account_selection(&PollOutcome::Updated("least_usage".into())),
            Some(Some(AccountSelectionMode::LeastUsage))
        );
        // An unrecognised level is WRITTEN as "no opinion" — it is a real
        // answer, not a failure, so it must displace a previous fleet mode.
        assert_eq!(
            next_account_selection(&PollOutcome::Updated("off".into())),
            Some(None)
        );
        // No row / absent / auth ⇒ no fleet opinion.
        assert_eq!(
            next_account_selection(&PollOutcome::UpdatedNoRow),
            Some(None)
        );
        assert_eq!(
            next_account_selection(&PollOutcome::ResetOff(404)),
            Some(None)
        );
        // The loop never produces ResetOff(401) for this domain (see
        // `account_selection_outcome_for_error`), but the pure mapper stays
        // total over the enum.
        assert_eq!(
            next_account_selection(&PollOutcome::ResetOff(401)),
            Some(None)
        );
        // Unpaired or transient ⇒ NO write: last-good is kept.
        assert_eq!(next_account_selection(&PollOutcome::SkippedNoJwt), None);
        assert_eq!(
            next_account_selection(&PollOutcome::Kept("request: timeout".into())),
            None
        );
    }

    #[test]
    fn account_selection_body_maps_no_row_to_no_opinion_and_rows_to_their_level() {
        let decode = |raw: &str| serde_json::from_str::<FleetPolicyResponse>(raw).unwrap();
        // What coord answers for a tenant that never set the domain.
        let no_row = decode(
            r#"{"domain":"account_selection_mode","effective_level":"off","resolved_scope":"none"}"#,
        );
        assert_eq!(
            account_selection_outcome_for_body(&no_row),
            PollOutcome::UpdatedNoRow
        );
        assert_eq!(
            next_account_selection(&account_selection_outcome_for_body(&no_row)),
            Some(None)
        );
        // An explicit tenant row.
        let row =
            decode(r#"{"effective_level":" highest_expected_usage ","resolved_scope":"tenant"}"#);
        assert_eq!(
            account_selection_outcome_for_body(&row),
            PollOutcome::Updated("highest_expected_usage".into())
        );
        assert_eq!(
            next_account_selection(&account_selection_outcome_for_body(&row)),
            Some(Some(AccountSelectionMode::HighestExpectedUsage))
        );
        // A 2xx with no level at all is "no opinion", not an error.
        let bare = decode(r#"{"domain":"account_selection_mode"}"#);
        assert_eq!(
            next_account_selection(&account_selection_outcome_for_body(&bare)),
            Some(None)
        );
        // Fetch failures: a 404 resets to no opinion; a 401 KEEPS last-good
        // (a credential blip must not flip every unpinned machine's rotation);
        // unpaired and transient failures write nothing.
        assert_eq!(
            next_account_selection(&account_selection_outcome_for_error(
                FetchError::AuthOrAbsent(404)
            )),
            Some(None)
        );
        assert!(matches!(
            account_selection_outcome_for_error(FetchError::AuthOrAbsent(401)),
            PollOutcome::Kept(_)
        ));
        assert_eq!(
            next_account_selection(&account_selection_outcome_for_error(
                FetchError::AuthOrAbsent(401)
            )),
            None
        );
        assert_eq!(
            next_account_selection(&account_selection_outcome_for_error(FetchError::NoJwt)),
            None
        );
        assert_eq!(
            next_account_selection(&account_selection_outcome_for_error(FetchError::Failed(
                "x".into()
            ))),
            None
        );
    }

    /// The reader, the pin guard and the dial agree on every value the cache
    /// can hold.
    #[test]
    fn account_selection_pin_reader_and_dial_agree() {
        {
            let pin = pin_account_selection_for_test(Some(AccountSelectionMode::Manual));
            assert_eq!(
                fleet_account_selection_mode(),
                Some(AccountSelectionMode::Manual)
            );
            assert_eq!(dial_snapshot().account_selection_mode, Some("manual"));
            pin.set(None);
            assert_eq!(fleet_account_selection_mode(), None);
            assert_eq!(dial_snapshot().account_selection_mode, None);
            pin.set(Some(AccountSelectionMode::HighestExpectedUsage));
        }
        let _pin = pin_account_selection_for_test(None);
        assert_eq!(fleet_account_selection_mode(), None);
        assert_eq!(
            describe_account_selection(None),
            "(no fleet opinion — local mode governs)"
        );
        assert_eq!(
            describe_account_selection(Some(AccountSelectionMode::LeastUsage)),
            "least_usage"
        );
    }
}

/// The egress half of the poller: how a decoded coord body maps onto the
/// switch cache (plan 2026-10-10-spec-front-end-phase-9-generic-boundary).
#[cfg(test)]
mod egress_poll_tests {
    use super::*;
    use crate::egress::{CoordAnswer, CoordOrigin, Decision, Level};

    fn body(json: &str) -> Result<FleetPolicyResponse, FetchError> {
        Ok(serde_json::from_str(json).expect("decode"))
    }

    #[test]
    fn an_egress_aware_no_row_answer_is_classified_by_its_default_source() {
        let r =
            body(r#"{"effective_level":"on","resolved_scope":"none","default_source":"product"}"#);
        assert_eq!(egress_answer_for(&r).unwrap(), CoordAnswer::NoOpinion);
        assert_eq!(egress_log_key(&r), "product-default");
        let r = body(
            r#"{"effective_level":"off","resolved_scope":"none","default_source":"deployment_profile"}"#,
        );
        assert_eq!(
            egress_answer_for(&r).unwrap(),
            CoordAnswer::Authoritative(Decision {
                level: Level::Off,
                decided_by: CoordOrigin::DeploymentProfile
            })
        );
        assert_eq!(egress_log_key(&r), "answer:off:deployment_profile");
    }

    #[test]
    fn a_tenant_row_is_recorded_even_from_a_coord_without_default_source() {
        let r = body(r#"{"effective_level":"off","resolved_scope":"tenant"}"#);
        assert_eq!(
            egress_answer_for(&r).unwrap(),
            CoordAnswer::Authoritative(Decision {
                level: Level::Off,
                decided_by: CoordOrigin::TenantRow
            })
        );
    }

    #[test]
    fn a_pre_egress_coord_no_row_answer_is_not_recorded() {
        // Today's coord answers every unknown domain `off` with no
        // default_source; recording it would switch all six flows off.
        let r = body(r#"{"effective_level":"off","resolved_scope":"none","default_source":null}"#);
        assert_eq!(
            egress_answer_for(&r).unwrap(),
            CoordAnswer::NotAnEgressAnswer
        );
        assert_eq!(egress_log_key(&r), "coord-predates-egress");
    }

    /// H1: coord's PRODUCT default (no row, `default_source: "product"`) is
    /// coord having no opinion — it must not outrank the machine profile's
    /// `egress.default: off`, neither on the first poll nor after a restart
    /// that reads the persisted store.
    #[test]
    fn a_product_default_answer_never_outranks_a_profile_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("egress-levels.json");
        let flow = crate::egress::Flow::CodeMirror;
        let r =
            body(r#"{"effective_level":"on","resolved_scope":"none","default_source":"product"}"#);

        let scope = crate::egress::ScopeKey::new("http://coord.example", None);
        let first =
            crate::egress::EgressState::new(Some(path.clone()), Some(Level::Off), scope.clone());
        apply_egress_result(&first, &scope, flow, &r);
        assert!(
            !first.permit(flow).allowed,
            "first poll: the profile's off must hold"
        );

        let restarted = crate::egress::EgressState::new(Some(path), Some(Level::Off), scope);
        assert!(
            !restarted.permit(flow).allowed,
            "after restart: coord's product default must not outrank the profile"
        );
    }

    /// Re-review 1: answers are filed under the tenant of the credential the
    /// poll actually PRESENTED (its `tenant_id` claim), the tenant coord
    /// answered for — not a separate pin read.
    #[test]
    fn a_poll_is_filed_under_the_presented_credentials_tenant() {
        use base64::Engine;
        let t = uuid::Uuid::from_u128(0x5eed);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::json!({ "tenant_id": t.to_string() }).to_string());
        let jwt = format!("e30.{payload}.sig");
        let scope = egress_poll_scope("http://coord.example", Some(&jwt), None);
        assert_eq!(scope.tenant_id, Some(t));
    }

    /// Re-review 1, with the REAL resolvers: a device paired to tenant T and not
    /// pinned stamps its sessions with T (`default_binding_tenant`, which
    /// `resolve_new_session_tenant` falls to when unpinned), and its poll is
    /// filed under T because the presented credential names T. The session's
    /// lookup, the default scope's, and the poll's key therefore agree.
    #[test]
    fn the_poll_key_and_the_session_stamp_resolve_to_the_same_tenant() {
        use base64::Engine;
        let t = uuid::Uuid::from_u128(0xd00d);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("paired_user.json"),
            serde_json::json!({ "default_tenant_id": t.to_string() }).to_string(),
        )
        .unwrap();
        let stamped = match crate::auth::default_binding_tenant_in(dir.path()) {
            crate::auth::BindingTenantRead::Bound(t) => Some(t),
            other => panic!("expected a bound tenant, got {other:?}"),
        };
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::json!({ "tenant_id": t.to_string() }).to_string());
        let presented = format!("e30.{payload}.sig");

        let base = "http://coord.example";
        let poll_scope = egress_poll_scope(base, Some(&presented), stamped);
        let state = crate::egress::EgressState::new(
            None,
            None,
            crate::egress::ScopeKey::new(base, stamped),
        );
        let off = body(r#"{"effective_level":"off","resolved_scope":"tenant"}"#);
        let flow = crate::egress::Flow::TerminalStream;
        apply_egress_result(&state, &poll_scope, flow, &off);

        assert_eq!(poll_scope.tenant_id, stamped);
        assert_eq!(
            state.permit_for(flow, stamped).source.as_str(),
            "coord",
            "the session's lookup finds the polled decision"
        );
        assert!(!state.permit_for(flow, stamped).allowed);
        assert!(!state.permit(flow).allowed, "and so does the default scope");
        // A session of a tenant nobody polled is UNKNOWN, never the default.
        let other = state.permit_for(flow, Some(uuid::Uuid::from_u128(0xbeef)));
        assert_eq!(other.source.as_str(), "unknown");
        assert!(!other.allowed);
    }

    /// Re-review 2+4: every bound tenant is polled with its own credential.
    #[test]
    fn every_bound_tenant_is_polled_with_its_own_credential() {
        let src = include_str!("fleet_policy_poller.rs");
        let poll = src.split_once("async fn poll_egress_once(").unwrap().1;
        let poll = poll.split_once("\n}\n").unwrap().0;
        assert!(poll.contains("egress_poll_tenants()"), "{poll}");
        assert!(poll.contains("device_bearer_for(Some(&tenant))"), "{poll}");
    }

    /// L2: the six domain fetches run concurrently, not one after another.
    #[test]
    fn the_six_egress_fetches_run_concurrently() {
        let src = include_str!("fleet_policy_poller.rs");
        let poll = src.split_once("async fn poll_egress_with<").unwrap().1;
        let poll = poll.split_once("\n}\n").unwrap().0;
        assert!(poll.contains("join_all("), "{poll}");
    }

    fn fetch_errors() -> Vec<FetchError> {
        vec![
            FetchError::NoJwt,
            FetchError::AuthOrAbsent(401),
            FetchError::AuthOrAbsent(404),
            FetchError::Failed("network".into()),
            FetchError::Failed("coord 503".into()),
        ]
    }

    fn jwt_for(tenant: uuid::Uuid) -> String {
        use base64::Engine;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::json!({ "tenant_id": tenant.to_string() }).to_string());
        format!("e30.{payload}.sig")
    }

    /// C1: a failed poll (no credential, 401, 404, network, 5xx) records
    /// NOTHING: a decision already held stays as it was — in memory and on
    /// disk — and the store file is not rewritten.
    #[test]
    fn a_failed_poll_records_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("egress-levels.json");
        let t = uuid::Uuid::from_u128(0xfa11);
        let scope = crate::egress::ScopeKey::new("http://coord.example", Some(t));
        let state = crate::egress::EgressState::new(Some(path.clone()), None, scope.clone());
        let flow = crate::egress::Flow::TerminalStream;
        let off = body(r#"{"effective_level":"off","resolved_scope":"tenant"}"#);
        apply_egress_result(&state, &scope, flow, &off);
        let stored = std::fs::read_to_string(&path).unwrap();
        for e in fetch_errors() {
            apply_egress_result(&state, &scope, flow, &Err(e));
            let v = state.permit(flow);
            assert!(!v.allowed);
            assert_eq!(v.source.as_str(), "coord", "the held decision is untouched");
            assert_eq!(
                v.source.decided_by(),
                Some(CoordOrigin::TenantRow),
                "and still a tenant row"
            );
        }
        let after = std::fs::read_to_string(&path).unwrap();
        let strip = |raw: &str| {
            let mut v: serde_json::Value = serde_json::from_str(raw).unwrap();
            v.as_object_mut().unwrap().remove("written_at");
            v
        };
        assert_eq!(strip(&after), strip(&stored), "nothing was persisted");
    }

    /// C1: an UNKNOWN tenant stays UNKNOWN (refusing) through an error tick,
    /// and nothing is persisted, so a fresh process reading the store still
    /// refuses.
    #[test]
    fn an_error_tick_leaves_an_unknown_tenant_refusing_also_after_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("egress-levels.json");
        let t = uuid::Uuid::from_u128(0xfa12);
        let scope = crate::egress::ScopeKey::new("http://coord.example", Some(t));
        let state = crate::egress::EgressState::new(Some(path.clone()), None, scope.clone());
        for e in fetch_errors() {
            for flow in crate::egress::Flow::ALL {
                apply_egress_result(&state, &scope, flow, &Err(e.clone()));
            }
        }
        for flow in crate::egress::Flow::ALL {
            let v = state.permit(flow);
            assert!(!v.allowed, "{flow:?}: an unanswered tenant refuses");
            assert_eq!(v.source.as_str(), "unknown", "{flow:?}");
        }
        assert!(!path.exists(), "an error tick persists nothing");
        let reloaded = crate::egress::EgressState::new(Some(path), None, scope);
        for flow in crate::egress::Flow::ALL {
            let v = reloaded.permit(flow);
            assert!(!v.allowed, "{flow:?}: still refusing after reload");
            assert_eq!(v.source.as_str(), "unknown", "{flow:?}");
        }
    }

    /// C1: only a SUCCESSFUL response lacking `default_source` marks the scope
    /// answered (coord replied; it just predates the egress family).
    #[test]
    fn only_a_successful_answer_marks_an_unknown_scope_answered() {
        let t = uuid::Uuid::from_u128(0xfa13);
        let scope = crate::egress::ScopeKey::new("http://coord.example", Some(t));
        let state = crate::egress::EgressState::new(None, None, scope.clone());
        let flow = crate::egress::Flow::CodeMirror;
        let pre = body(r#"{"effective_level":"off","resolved_scope":"none"}"#);
        apply_egress_result(&state, &scope, flow, &pre);
        assert_ne!(state.permit(flow).source.as_str(), "unknown");
    }

    /// Re-review M2: only a FULLY read, genuinely credential-less device is an
    /// unbound one — an unreadable slot store, an unreadable binding file, an
    /// unreadable token, or a token naming no tenant are each incomplete.
    #[test]
    fn only_a_fully_read_credential_less_device_is_a_complete_empty_enumeration() {
        use crate::auth::BindingTenantRead as B;
        use crate::secure_storage::StoredTokenRead as T;
        let t = uuid::Uuid::from_u128(0xe1);
        let claimless = {
            use base64::Engine;
            let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"sub":"x"}"#);
            format!("e30.{payload}.sig")
        };
        assert_eq!(
            enumerate_bound_tenants(Ok(vec![]), B::Unbound, T::Absent),
            (vec![], true),
            "nothing anywhere, every source read"
        );
        assert_eq!(
            enumerate_bound_tenants(Err(()), B::Unbound, T::Absent),
            (vec![], false),
            "slot store unreadable"
        );
        assert_eq!(
            enumerate_bound_tenants(Ok(vec![]), B::Unknown, T::Absent),
            (vec![], false),
            "binding file unreadable"
        );
        assert_eq!(
            enumerate_bound_tenants(Ok(vec![]), B::Unbound, T::Unreadable("x".into())),
            (vec![], false),
            "token store unreadable"
        );
        assert_eq!(
            enumerate_bound_tenants(Ok(vec![]), B::Unbound, T::Present(claimless)),
            (vec![], false),
            "a token that names no tenant"
        );
        assert_eq!(
            enumerate_bound_tenants(Ok(vec![]), B::Bound(t), T::Present(jwt_for(t))),
            (vec![t], true)
        );
    }

    /// Item 5 (behavioural): a poll whose fetches all FAIL does not move the
    /// default scope to the new tenant — no answer for it was applied.
    #[tokio::test]
    async fn a_failed_poll_does_not_move_the_default_scope() {
        let base = "http://coord.example";
        let a = uuid::Uuid::from_u128(0xa);
        let b = uuid::Uuid::from_u128(0xb);
        let state = crate::egress::EgressState::new(
            None,
            None,
            crate::egress::ScopeKey::new(base, Some(a)),
        );
        let mut logged = std::collections::HashMap::new();
        poll_egress_with(
            &state,
            base,
            Some(b),
            vec![(b, Some(jwt_for(b)))],
            true,
            |_domain, _bearer| async { Err(FetchError::Failed("down".into())) },
            &mut logged,
        )
        .await;
        assert_eq!(
            state.current_scope().tenant_id,
            Some(a),
            "the move waits for an applied answer"
        );
    }

    /// m5 (behavioural): every bound tenant is polled with ITS OWN credential,
    /// each answer filed under that tenant; a tenant with no credential is not
    /// asked and stays UNKNOWN; the bound set is recorded.
    #[tokio::test]
    async fn every_bound_tenant_is_polled_with_its_own_credential_behaviourally() {
        let base = "http://coord.example";
        let a = uuid::Uuid::from_u128(0xa1);
        let b = uuid::Uuid::from_u128(0xb1);
        let c = uuid::Uuid::from_u128(0xc1);
        let (ja, jb) = (jwt_for(a), jwt_for(b));
        let state = crate::egress::EgressState::new(
            None,
            None,
            crate::egress::ScopeKey::new(base, Some(a)),
        );
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let mut logged = std::collections::HashMap::new();
        let ja2 = ja.clone();
        poll_egress_with(
            &state,
            base,
            Some(a),
            vec![(a, Some(ja.clone())), (b, Some(jb.clone())), (c, None)],
            true,
            |domain, bearer| {
                let seen = seen.clone();
                let off = bearer == ja2;
                async move {
                    seen.lock().unwrap().push((domain.to_string(), bearer));
                    let level = if off { "off" } else { "on" };
                    Ok(serde_json::from_str(&format!(
                        r#"{{"effective_level":"{level}","resolved_scope":"tenant"}}"#
                    ))
                    .unwrap())
                }
            },
            &mut logged,
        )
        .await;
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen.len(),
            12,
            "six domains for each tenant with a credential"
        );
        assert_eq!(seen.iter().filter(|(_, b)| *b == ja).count(), 6);
        assert_eq!(seen.iter().filter(|(_, b)| *b == jb).count(), 6);
        for flow in crate::egress::Flow::ALL {
            let va = state.permit_for(flow, Some(a));
            assert!(!va.allowed && va.source.as_str() == "coord", "{flow:?} A");
            let vb = state.permit_for(flow, Some(b));
            assert!(vb.allowed && vb.source.as_str() == "coord", "{flow:?} B");
            let vc = state.permit_for(flow, Some(c));
            assert!(!vc.allowed && vc.source.as_str() == "unknown", "{flow:?} C");
        }
        assert_eq!(state.bound_tenants(), vec![a, b, c]);
    }

    /// m5 (behavioural): the six fetches for a tenant run CONCURRENTLY — each
    /// waits on a six-party barrier, which a sequential poll never releases.
    #[tokio::test]
    async fn the_six_egress_fetches_run_concurrently_behaviourally() {
        let base = "http://coord.example";
        let a = uuid::Uuid::from_u128(0xa2);
        let state = crate::egress::EgressState::new(
            None,
            None,
            crate::egress::ScopeKey::new(base, Some(a)),
        );
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(6));
        let mut logged = std::collections::HashMap::new();
        poll_egress_with(
            &state,
            base,
            Some(a),
            vec![(a, Some(jwt_for(a)))],
            true,
            |_domain, _bearer| {
                let barrier = barrier.clone();
                async move {
                    match tokio::time::timeout(Duration::from_secs(5), barrier.wait()).await {
                        Ok(_) => Ok(serde_json::from_str(
                            r#"{"effective_level":"off","resolved_scope":"tenant"}"#,
                        )
                        .unwrap()),
                        Err(_) => Err(FetchError::Failed("sequential".into())),
                    }
                }
            },
            &mut logged,
        )
        .await;
        for flow in crate::egress::Flow::ALL {
            assert_eq!(
                state.permit_for(flow, Some(a)).source.as_str(),
                "coord",
                "{flow:?}: every fetch completed together"
            );
        }
    }

    #[test]
    fn the_egress_poll_runs_inside_the_poller_loop() {
        let src = include_str!("fleet_policy_poller.rs");
        let loop_body = src
            .split_once("async fn poller_loop(")
            .expect("poller_loop")
            .1
            .split_once("\nasync fn fetch_fleet_policy(")
            .expect("fetch_fleet_policy follows the loop")
            .0;
        assert!(loop_body.contains("poll_egress_once(&mut last_logged_egress).await"));
        let poll = src.split_once("async fn poll_egress_once(").unwrap().1;
        let poll = poll.split_once("\n}\n").unwrap().0;
        assert!(poll.contains("fetch_fleet_policy_with(domain, &bearer)"));
        assert!(poll.contains("spawn_blocking_tracked(crate::session::resolve_new_session_tenant)"));
        assert!(poll.contains("poll_egress_with("));
        let core = src.split_once("async fn poll_egress_with<").unwrap().1;
        let core = core.split_once("\n}\n").unwrap().0;
        assert!(core.contains("crate::egress::Flow::ALL"));
        assert!(core.contains("egress_poll_scope(base, Some(&bearer), Some(tenant))"));
        assert!(core.contains("apply_egress_result(state, &scope, flow, &result)"));
    }
}
