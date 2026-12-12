//! Repo → owning-tenant resolution, with the caches that make it affordable in
//! a periodic loop.
//!
//! Phase 6 of `2026-08-29-runner-work-scoped-writes-default-tenant-credential`.
//!
//! # Why this lives in the LIB crate
//!
//! The lookup started life inside the binary's `repo_detection` module as a
//! `#[tauri::command]` feeding a spawn-picker default. Its real consumer is now
//! the plan → work-unit adapter, which is a **lib** module
//! ([`crate::plan_workunit_adapter`]) and cannot reach the binary's tree at
//! all. So the resolution, the caches and the wire parsing live here, and the
//! binary keeps only the Tauri command surface over them.
//!
//! # Why it returns a [`TenantScope`] and not an `Option<Uuid>`
//!
//! `Option<Uuid>` collapses "coord says this repo has no owner" into "coord did
//! not answer". Feeding that collapse into credential selection is the
//! absence-is-not-zero trap (served policy `verification-and-evidence`
//! `silent-empty-is-unknown`): the caller would present the DEFAULT binding's
//! JWT on a row it could not attribute, which on a multi-bound device is a
//! cross-tenant write. [`TenantScope`] keeps the two apart, and D2's degrade
//! rule then does the right thing with each.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::sync::RwLock;
use tracing::debug;
use uuid::Uuid;

use crate::auth::TenantScope;

/// `repo slug → owning tenants` as coord reports it on
/// `GET /coord/canonical-repos`.
///
/// A registered repo with NO owner (`canonical_repos.tenant_id IS NULL`, the
/// unscoped-pilot default) maps to an empty [`RepoOwners`], which is distinct
/// from "repo absent" — the KEY set is what [`is_repo_registered`] answers from.
///
/// **Several owners are representable** (plan
/// `2026-09-20-a-sessions-tenant-follows-its-repo-and-every-coord-answer-names-its-tenant`
/// Phase 2). This map used to be `HashMap<String, Option<String>>`, so a repo
/// served twice collapsed to whichever row came last — a silent pick among
/// owners. `coord.tenant_repos`'s primary key is `(tenant_id, repo)`, so a
/// repo legitimately belonging to several tenants is a real shape, and every
/// reader below must see all of them rather than a guess.
pub type CanonicalRepos = HashMap<String, RepoOwners>;

/// The owners coord served for one repo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoOwners {
    /// Every distinct, parseable tenant id served for the repo, in first-seen
    /// order. Empty for a registered-but-unowned repo.
    pub tenants: Vec<Uuid>,
    /// Served `tenant_id` values that do not parse as a uuid. A shape we do
    /// not understand is not an absence, so its presence makes every reader
    /// answer UNKNOWN rather than silently dropping it.
    pub malformed: Vec<String>,
}

impl RepoOwners {
    fn add(&mut self, raw: &str) {
        match Uuid::parse_str(raw.trim()) {
            Ok(t) => {
                if !self.tenants.contains(&t) {
                    self.tenants.push(t);
                }
            }
            Err(_) => self.malformed.push(raw.to_string()),
        }
    }
}

/// How long a cached coord snapshot or `git remote` answer stands.
///
/// Sized against the plan adapter's ~68s reconcile cycle: short enough that a
/// repo which GAINS a tenant is picked up on the next cycle without restarting
/// the runner, long enough that one cycle costs one lookup rather than one per
/// artifact.
pub const CACHE_TTL: Duration = Duration::from_secs(60);

/// HTTP budget for `GET /coord/canonical-repos` (the credential-scope path's
/// read; the cwd resolver reads `GET /coord/repos/tenants` instead).
const CANONICAL_REPOS_HTTP_TIMEOUT: Duration = Duration::from_secs(4);

// ===========================================================================
// slug parsing
// ===========================================================================

/// `owner/name` for the checkout at `working_dir`, via
/// `git remote get-url origin`. `None` when the directory is not a checkout,
/// has no `origin`, or `git` failed.
///
/// A lossy projection of [`probe_repo`] kept for the callers whose only
/// question is "which repo, if any" — the spawn picker's registration nudge and
/// the credential-scope path, both of which treat every miss alike. A caller
/// that must tell "not a repo" from "could not look" reads [`probe_repo`].
///
/// Blocking: shells out. Callers on an async runtime go through
/// [`tenant_scope_for_path`], which dispatches it to `spawn_blocking` and
/// caches the answer.
pub fn detect_repo_slug(working_dir: &str) -> Option<String> {
    match probe_repo(working_dir, REMOTE_PROBE_BUDGET) {
        RepoProbe::Slug(s) => Some(s),
        _ => None,
    }
}

/// Budget for one `git remote get-url origin`. This is not periodic, but it IS
/// burst-prone: it fires once per `terminal_create`, and ~130 concurrent
/// session spawns were observed during the 2026-08-30 wedge. 130 unbounded
/// `.output()` calls behind one wedged git is 130 blocking-pool threads.
const REMOTE_PROBE_BUDGET: Duration = Duration::from_secs(20);

/// What `git remote get-url origin` established about a directory — with
/// "could not look" kept apart from "there is nothing to look at".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoProbe {
    /// No `.git` in the directory or any ancestor: not inside a checkout.
    NotACheckout,
    /// A GitHub `owner/name` slug.
    Slug(String),
    /// The checkout's origin is not a GitHub remote, so coord's registry (which
    /// holds GitHub slugs) cannot have registered it. Carries the remote URL.
    NotGithub(String),
    /// `git` did not answer: it exited non-zero (no `origin` remote, or a
    /// `.git` that is not a readable checkout), could not be spawned, timed
    /// out, or its output was truncated. UNKNOWN — never "not a repo".
    Failed(String),
}

/// Run `git remote get-url origin` in `working_dir` under `budget` and classify
/// the answer. Blocking: shells out.
pub fn probe_repo(working_dir: &str, budget: Duration) -> RepoProbe {
    if !has_git_ancestor(Path::new(working_dir)) {
        return RepoProbe::NotACheckout;
    }
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(["-C", working_dir, "remote", "get-url", "origin"]);
    match crate::process_helpers::run_probe(cmd, budget, "repo_tenant: git remote get-url origin") {
        crate::process_helpers::ProbeOutcome::Captured(stdout) => {
            let url = String::from_utf8_lossy(&stdout).trim().to_string();
            match parse_repo_slug(&url) {
                Some(slug) => RepoProbe::Slug(slug),
                None => RepoProbe::NotGithub(url),
            }
        }
        crate::process_helpers::ProbeOutcome::Degraded(reason) => RepoProbe::Failed(format!(
            "git remote get-url origin did not answer ({reason:?})"
        )),
    }
}

/// Does `dir` or any ancestor contain a `.git`? Mirrors git's own repository
/// discovery walk, and exists purely as a NEGATIVE fast path: forking `git` for
/// a directory that provably has no repository above it is a process spawn to
/// learn nothing.
///
/// Both shapes count — `.git` is a directory in a clone and a FILE in a linked
/// worktree, and the runner is full of the latter. A `GIT_DIR` environment
/// override is deliberately not honoured: it would make this answer disagree
/// with the `git` invocation below, and nothing in the runner sets one for
/// these probes.
fn has_git_ancestor(dir: &Path) -> bool {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if d.join(".git").exists() {
            return true;
        }
        cur = d.parent();
    }
    false
}

/// The hosts whose `owner/name` path is a slug in coord's canonical-repo
/// registry. Anything else must not be mapped onto a GitHub slug.
fn is_github_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("github.com") || host.eq_ignore_ascii_case("www.github.com")
}

/// `owner/name` from a git remote URL (SSH or HTTP(S)). Split from the process
/// spawn so the shapes are unit-testable.
pub fn parse_repo_slug(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }

    // SSH: git@github.com:owner/name.git
    if let Some(rest) = url.strip_prefix("git@") {
        let (host, after_colon) = rest.split_once(':')?;
        // Coord's canonical-repo registry holds GitHub `owner/name` slugs. A
        // remote on any other host is a different repo that merely shares the
        // two path segments, so it has no slug here at all.
        if !is_github_host(host) {
            return None;
        }
        let slug = after_colon.trim_end_matches(".git");
        if slug.contains('/') && !slug.is_empty() {
            return Some(slug.to_string());
        }
    }

    // HTTPS: https://github.com/owner/name.git (or http)
    if url.starts_with("https://") || url.starts_with("http://") || url.starts_with("ssh://") {
        if let Ok(parsed) = url::Url::parse(url) {
            if !parsed.host_str().is_some_and(is_github_host) {
                return None;
            }
            let path = parsed
                .path()
                .trim_start_matches('/')
                .trim_end_matches(".git");
            let parts: Vec<&str> = path.splitn(3, '/').collect();
            if parts.len() >= 2 && !parts[0].is_empty() && !parts[1].is_empty() {
                return Some(format!("{}/{}", parts[0], parts[1]));
            }
        }
    }

    None
}

// ===========================================================================
// coord read
// ===========================================================================

async fn fetch_registered_repos() -> Result<CanonicalRepos, String> {
    let (base, _coord_base_source) = crate::profiles::coord_base_with_source();
    let base = base.trim_end_matches('/');
    let url = format!("{base}/coord/canonical-repos");

    let client = qontinui_runner_lib::outbound_net::client_builder()
        // Strictly below CWD_TENANT_BUDGET, so a slow coord surfaces as this
        // read's own error (named) rather than the resolver's generic timeout.
        .timeout(CANONICAL_REPOS_HTTP_TIMEOUT)
        .build()
        .map_err(|e| format!("build http client: {e}"))?;

    // coord-tenant-scope(device): coord's own `get_list` says it — "gate-only with FleetPrincipal ... The registry is a fleet-wide repo set (not tenant-partitioned at the read surface ...), so gate-only is correct; no tenant scoping applies" (`data/canonical_repos.rs:2198-2203`). The default binding is correct by construction, and this read could not be tenant-scoped anyway: it is what RESOLVES every other repo's tenant, so scoping it on one would be circular.
    let resp = crate::auth::attach_device_auth(client.get(&url))
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "GET /coord/canonical-repos returned {}",
            resp.status().as_u16()
        ));
    }

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("parse canonical-repos body: {e}"))?;

    parse_canonical_repos(&body)
}

/// Project coord's `GET /coord/canonical-repos` body into `repo → tenant_id`.
/// Split out from the transport so the shape contract is unit-testable.
///
/// A repo served on several rows ACCUMULATES its owners instead of the last row
/// winning — see [`CanonicalRepos`].
///
/// A body without a `canonical_repos` ARRAY is an `Err`, not an empty
/// registry: a 2xx in a shape we do not understand established nothing, and
/// an empty map would read on as "every repo is unregistered". A `tenant_id`
/// that is neither a string nor null is recorded as malformed for the same
/// reason.
fn parse_canonical_repos(body: &serde_json::Value) -> Result<CanonicalRepos, String> {
    let arr = body
        .get("canonical_repos")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "canonical-repos body carries no `canonical_repos` array".to_string())?;
    let mut out = CanonicalRepos::new();
    for item in arr {
        let Some(repo) = item.get("repo").and_then(|r| r.as_str()) else {
            continue;
        };
        let owners = out.entry(repo.to_string()).or_default();
        match item.get("tenant_id") {
            None | Some(serde_json::Value::Null) => {}
            Some(serde_json::Value::String(raw)) => owners.add(raw),
            Some(other) => owners.malformed.push(other.to_string()),
        }
    }
    Ok(out)
}

// ===========================================================================
// coord read: GET /coord/repos/tenants (the cwd resolver's source)
// ===========================================================================

/// HTTP budget for `GET /coord/repos/tenants` — strictly below
/// [`CWD_TENANT_BUDGET`] minus the git probe's share.
const REPO_TENANTS_HTTP_TIMEOUT: Duration = Duration::from_secs(4);

/// The `source` the cwd resolver records on a [`CwdTenant::Resolved`] answer:
/// the table coord's tenants-for-repo door reads ownership from (it serves the
/// same string as its own `source` field).
pub const REPO_TENANTS_SOURCE: &str = "coord.tenant_repos";

/// What coord's `GET /coord/repos/tenants` said about one repo (plan
/// `2026-09-20-a-sessions-tenant-follows-its-repo-and-every-coord-answer-names-its-tenant`
/// Phase 3's door, read here by Phase 4).
///
/// The door answers from `coord.tenant_repos` INTERSECTED with the calling
/// device's `coord.tenant_devices` bindings, so `None` means "no tenant THIS
/// DEVICE is bound to owns the repo" — a repo owned only by a foreign tenant
/// reads `None` by design, and its id never reaches this process. "Could not
/// look" is never one of these: coord answers that with a non-2xx, which
/// [`fetch_repo_tenants`] returns as `Err`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoTenantsAnswer {
    /// The repo coord answered for — its NORMALIZED (lowercase `owner/name`)
    /// spelling of what was asked.
    pub repo: String,
    pub status: RepoTenantsStatus,
    /// Every owning tenant coord served, in its order. Length agrees with
    /// `status` ([`parse_repo_tenants`] refuses a body where it does not).
    pub tenants: Vec<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoTenantsStatus {
    /// Exactly one bound tenant owns the repo.
    Resolved,
    /// Coord looked; no tenant this device is bound to owns the repo.
    None,
    /// Several bound tenants own the repo.
    Several,
}

/// Project a `GET /coord/repos/tenants` 200 body into a [`RepoTenantsAnswer`].
/// Split out from the transport so the shape contract is unit-testable.
///
/// Every shape this does not fully understand is an `Err`, never an empty
/// answer: an unknown `status`, a missing `tenants` array, a `tenant_id` that
/// does not parse, or a tenant count that contradicts the `status` (a
/// `resolved` with two tenants is not something to pick from).
pub fn parse_repo_tenants(body: &serde_json::Value) -> Result<RepoTenantsAnswer, String> {
    let repo = body
        .get("repo")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "repo-tenants body carries no `repo` string".to_string())?
        .to_string();
    let status = match body.get("status").and_then(|v| v.as_str()) {
        Some("resolved") => RepoTenantsStatus::Resolved,
        Some("none") => RepoTenantsStatus::None,
        Some("several") => RepoTenantsStatus::Several,
        Some(other) => return Err(format!("repo-tenants body has an unknown status `{other}`")),
        None => return Err("repo-tenants body carries no `status` string".to_string()),
    };
    let rows = body
        .get("tenants")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "repo-tenants body carries no `tenants` array".to_string())?;
    let mut tenants = Vec::with_capacity(rows.len());
    for row in rows {
        let raw = row
            .get("tenant_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("repo-tenants row has no `tenant_id` string: {row}"))?;
        let t = Uuid::parse_str(raw.trim())
            .map_err(|_| format!("repo-tenants row has an unparseable tenant_id `{raw}`"))?;
        if !tenants.contains(&t) {
            tenants.push(t);
        }
    }
    let consistent = match status {
        RepoTenantsStatus::Resolved => tenants.len() == 1,
        RepoTenantsStatus::None => tenants.is_empty(),
        RepoTenantsStatus::Several => tenants.len() >= 2,
    };
    if !consistent {
        return Err(format!(
            "repo-tenants body is inconsistent: status {status:?} with {} tenant(s)",
            tenants.len()
        ));
    }
    Ok(RepoTenantsAnswer {
        repo,
        status,
        tenants,
    })
}

/// Why a `GET /coord/repos/tenants` read established nothing. Every arm is
/// UNKNOWN; `transient` says whether asking again can change it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoTenantsError {
    pub reason: String,
    /// `false` ONLY for a `400` — coord refusing the repo spelling, a fact
    /// about the repo that no retry changes. Everything else may clear: a
    /// transport error, a timeout, a 5xx, an unreadable body, a `404` (a coord
    /// that predates the door, or a proxy mid-deploy) and a `403` (a fact
    /// about the CURRENT credential — a session on the anonymous bootstrap
    /// credential becomes answerable once the runner's device JWT is back).
    pub transient: bool,
}

impl RepoTenantsError {
    /// What a probe arm that never needs coord ([`RepoProbe::NotACheckout`],
    /// [`RepoProbe::Failed`], [`RepoProbe::NotGithub`]) hands the classifier.
    /// The classifier answers those arms before reading it.
    fn not_consulted() -> Self {
        Self {
            reason: "not consulted".to_string(),
            transient: false,
        }
    }

    fn transient(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            transient: true,
        }
    }
}

/// Does a non-2xx status describe a standing refusal rather than a blip?
/// See [`RepoTenantsError::transient`]: only `400`.
fn repo_tenants_status_is_standing(status: u16) -> bool {
    status == 400
}

/// The `Err` text for a non-2xx from `GET /coord/repos/tenants`. Every such
/// answer is UNKNOWN — coord's own contract is that it never answers "could
/// not look" (`503`) or "will not say" (`403`) as `none` — and the typed
/// `error` code coord sends is carried so the reason names itself.
///
/// A `404` is a coord that predates the door. The door has been on every
/// serving instance since coord `35bca23b6` deployed, so the `canonical_repos`
/// fallback the plan allowed for this case is deleted (delete-over-deprecate,
/// no permanent dual path); a runner pointed at an older coord answers
/// UNKNOWN, which is true.
fn repo_tenants_refusal(status: u16, body: &serde_json::Value) -> String {
    let code = body.get("error").and_then(|v| v.as_str());
    match (status, code) {
        (404, None) => "GET /coord/repos/tenants returned 404 — this coord predates the \
                        tenants-for-repo door"
            .to_string(),
        (_, Some(code)) => format!("GET /coord/repos/tenants returned {status} ({code})"),
        (_, None) => format!("GET /coord/repos/tenants returned {status}"),
    }
}

async fn fetch_repo_tenants(slug: String) -> Result<RepoTenantsAnswer, RepoTenantsError> {
    let (base, _coord_base_source) = crate::profiles::coord_base_with_source();
    let base = base.trim_end_matches('/');
    let url = format!("{base}/coord/repos/tenants");

    let client = qontinui_runner_lib::outbound_net::client_builder()
        // Strictly below CWD_TENANT_BUDGET, so a slow coord surfaces as this
        // read's own error (named) rather than the resolver's generic timeout.
        .timeout(REPO_TENANTS_HTTP_TIMEOUT)
        .build()
        .map_err(|e| RepoTenantsError::transient(format!("build http client: {e}")))?;

    // coord-tenant-scope(device): the door is scoped BY the device — it answers `coord.tenant_repos ∩ the caller device's coord.tenant_devices bindings` and refuses a principal that does not prove a device (`repo_tenants_read.rs` "Who can ask"). The device credential is therefore the one the answer is defined over, not a default standing in for an unknown tenant; this read is also what DETERMINES a cwd's tenant, so scoping it on one would be circular.
    let resp = crate::auth::attach_device_auth(client.get(&url).query(&[("repo", slug.as_str())]))
        .send()
        .await
        .map_err(|e| RepoTenantsError::transient(format!("GET /coord/repos/tenants: {e}")))?;

    let status = resp.status();
    if !status.is_success() {
        // The typed refusal body is best-effort: an unreadable one still
        // leaves the status, which is already an UNKNOWN.
        let body = resp.json::<serde_json::Value>().await.unwrap_or_default();
        return Err(RepoTenantsError {
            reason: repo_tenants_refusal(status.as_u16(), &body),
            transient: !repo_tenants_status_is_standing(status.as_u16()),
        });
    }

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| RepoTenantsError::transient(format!("parse repo-tenants body: {e}")))?;

    // A 2xx we cannot read is treated as transient: a coord mid-deploy may
    // serve a shape the next instance does not.
    parse_repo_tenants(&body).map_err(RepoTenantsError::transient)
}

// ===========================================================================
// caches
// ===========================================================================

/// TTL'd SNAPSHOT of coord's canonical-repo map.
///
/// One snapshot rather than per-repo entries, because
/// `GET /coord/canonical-repos` returns the whole map in a single call: a
/// per-repo cache would issue N round-trips for N repos and still know nothing
/// about the repos it did not ask about. The snapshot is what bounds the plan
/// adapter — it scans every plan on a ~68s cycle, and this holds that to **at
/// most one coord lookup per cycle** however many plans (or repos) it walks.
///
/// **Negative answers are cached by construction**, which is the property the
/// common case needs today: every `canonical_repos` row had a NULL `tenant_id`
/// when Phase 1 measured them (2026-08-30), so a repo that resolves to no
/// tenant is the norm and must not be re-queried per plan. A repo ABSENT from
/// the snapshot is likewise answered from the snapshot, not by a lookup.
///
/// **Failures are cached too**, for the same bound and no other reason:
/// without it a coord outage turns one cycle into one 10s-timeout HTTP attempt
/// *per plan*. The cost is that a blip is remembered for [`CACHE_TTL`] —
/// acceptable because a *successful* read is already served up to that stale,
/// and because the stored `Err` is exactly what keeps
/// [`tenant_scope_for_repo_slug`] answering `Unresolved` rather than "this
/// repo has no tenant".
struct CanonicalRepoCache {
    ttl: Duration,
    /// `(fetched_at, outcome)`. `None` = never fetched.
    state: RwLock<Option<(Instant, Result<CanonicalRepos, String>)>>,
    /// SINGLE-FLIGHT for refreshes: a cold burst (every terminal spawn now
    /// resolves its repo's tenant) must cost one coord read, not one per
    /// caller. Held across the fetch; a waiter re-checks the snapshot after
    /// acquiring it and finds the winner's answer.
    refresh: tokio::sync::Mutex<()>,
}

impl CanonicalRepoCache {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            state: RwLock::new(None),
            refresh: tokio::sync::Mutex::new(()),
        }
    }

    async fn fresh_hit(&self, now: Instant) -> Option<Result<CanonicalRepos, String>> {
        let state = self.state.read().await;
        let (at, outcome) = state.as_ref()?;
        (now.saturating_duration_since(*at) < self.ttl).then(|| outcome.clone())
    }

    /// Read the snapshot, refreshing through `fetch` when it is cold or older
    /// than the TTL.
    ///
    /// `now` and `fetch` are INJECTED so both the hit and the expiry are
    /// exercised without a `sleep`: a test advances `now` by adding a
    /// `Duration` to a single `Instant` and counts how often `fetch` ran.
    async fn snapshot<F, Fut>(&self, now: Instant, fetch: F) -> Result<CanonicalRepos, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<CanonicalRepos, String>>,
    {
        if let Some(hit) = self.fresh_hit(now).await {
            return hit;
        }
        let _flight = self.refresh.lock().await;
        // Another caller may have refreshed while we waited for the flight.
        if let Some(hit) = self.fresh_hit(now).await {
            return hit;
        }
        let fresh = fetch().await;
        let mut state = self.state.write().await;
        *state = Some((now, fresh.clone()));
        fresh
    }

    /// Drop the snapshot so the next read refetches — used after a write that
    /// changes what coord would answer.
    async fn invalidate(&self) {
        *self.state.write().await = None;
    }
}

static CANONICAL_REPOS: once_cell::sync::Lazy<CanonicalRepoCache> =
    once_cell::sync::Lazy::new(|| CanonicalRepoCache::new(CACHE_TTL));

/// TTL'd `directory → owner/name slug` cache over `git remote get-url origin`.
///
/// The coord snapshot alone does not bound the adapter's cost: resolving an
/// artifact's owning repo starts from a filesystem path, and without this every
/// plan in a cycle would fork a `git` process. A repo's origin remote is about
/// as stable as a fact gets, so a TTL'd answer is honest; `None` (not a git
/// checkout, or `git` failed) is cached for the same reason coord's negative
/// answers are — it is the steady state for any non-repo directory.
///
/// Generic over the key so the same TTL'd, failure-aware cache also holds the
/// per-repo `GET /coord/repos/tenants` answers ([`REPO_TENANTS`]).
///
/// **Single-flight per key.** A cold burst for one key (every spawn into one
/// checkout, all at once) runs `detect` ONCE and every concurrent caller
/// shares that one result — including an uncacheable one, so a coord outage
/// costs one bounded read per burst rather than one per spawn. A caller that
/// arrives after the flight finished and finds nothing cached starts a new
/// flight, which is what "a failure is not remembered" means.
struct KeyCache<K, V> {
    ttl: Duration,
    entries: RwLock<HashMap<K, (Instant, V)>>,
    /// The in-flight `detect` per key. A `std` mutex, never held across an
    /// `.await`, so the [`FlightGuard`] can release an entry from `Drop` —
    /// which is what makes the removal survive cancellation.
    inflight: std::sync::Mutex<HashMap<K, Flight<V>>>,
}

type Flight<V> = std::sync::Arc<tokio::sync::OnceCell<V>>;

/// Removes a key's in-flight entry when a participant of that flight is
/// done — finished OR cancelled (a caller's budget ran out mid-await), so a
/// flight can never outlive its participants and be replayed stale later.
///
/// The entry goes once the flight has a result, or when the dropping guard is
/// its last participant (the map's `Arc` plus this guard's). A waiter
/// cancelled while the leader is still fetching leaves it alone, so the
/// leader's result is still shared.
struct FlightGuard<'a, K: std::hash::Hash + Eq, V> {
    inflight: &'a std::sync::Mutex<HashMap<K, Flight<V>>>,
    key: Option<K>,
    /// `Some` until `drop`, which takes it so this participant's handle is
    /// released while the lock is still held — two participants dropping
    /// concurrently then see an exact count, and the last one removes.
    flight: Option<Flight<V>>,
}

impl<K: std::hash::Hash + Eq, V> Drop for FlightGuard<'_, K, V> {
    fn drop(&mut self) {
        let (Some(key), Some(flight)) = (self.key.take(), self.flight.take()) else {
            return;
        };
        let mut inflight = self
            .inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ours = inflight
            .get(&key)
            .is_some_and(|f| std::sync::Arc::ptr_eq(f, &flight));
        // A FINISHED flight goes even while other participants still hold it:
        // a late joiner must never be handed its (possibly uncacheable) result.
        let done = flight.initialized() || std::sync::Arc::strong_count(&flight) <= 2;
        // Released under the lock, so the next participant's count is exact.
        drop(flight);
        if ours && done {
            inflight.remove(&key);
        }
    }
}

/// The directory-keyed instance of [`KeyCache`].
type DirCache<V> = KeyCache<PathBuf, V>;

/// The slug cache is the `Option<String>` instance of [`DirCache`].
type RepoSlugCache = DirCache<Option<String>>;

impl<K: std::hash::Hash + Eq + Clone, V: Clone> KeyCache<K, V> {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: RwLock::new(HashMap::new()),
            inflight: std::sync::Mutex::new(HashMap::new()),
        }
    }

    async fn fresh_hit<Q>(&self, key: &Q, now: Instant) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        let entries = self.entries.read().await;
        let (at, v) = entries.get(key)?;
        (now.saturating_duration_since(*at) < self.ttl).then(|| v.clone())
    }

    /// Answer for `dir` from the cache, else through `detect`, storing the
    /// fresh answer only when `cacheable` says so (a transient failure is not
    /// remembered — the next caller asks again).
    async fn lookup<Q, F, Fut>(
        &self,
        key: &Q,
        now: Instant,
        detect: F,
        cacheable: impl FnOnce(&V) -> bool,
    ) -> V
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ToOwned<Owned = K> + ?Sized,
        F: FnOnce() -> Fut,
        Fut: Future<Output = V>,
    {
        if let Some(hit) = self.fresh_hit(key, now).await {
            return hit;
        }
        let flight = {
            let mut inflight = self
                .inflight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inflight
                .entry(key.to_owned())
                .or_insert_with(|| std::sync::Arc::new(tokio::sync::OnceCell::new()))
                .clone()
        };
        // The guard OWNS this participant's only handle on the flight, so its
        // drop sees the true participant count.
        let guard = FlightGuard {
            inflight: &self.inflight,
            key: Some(key.to_owned()),
            flight: Some(flight),
        };
        // The guard holds the flight until it drops; borrow the cell from it.
        let Some(cell) = guard.flight.as_deref() else {
            // Unreachable — the field is only emptied by `drop` — but an
            // answer without single-flight beats a panic.
            return detect().await;
        };
        // Exactly one caller's `detect` runs; the rest wait on it. If that
        // caller is cancelled mid-flight (its budget ran out), the OnceCell
        // hands initialisation to the next waiter.
        let fresh = cell
            .get_or_init(move || async move {
                // A flight that finished between our cache miss and joining
                // has already stored its (cacheable) answer: use it.
                match self.fresh_hit(key, now).await {
                    Some(hit) => hit,
                    None => detect().await,
                }
            })
            .await
            .clone();
        if cacheable(&fresh) {
            let mut entries = self.entries.write().await;
            // Prune expired entries on every insert, so directories that are
            // never asked about again (every spawn's cwd) do not accumulate.
            let ttl = self.ttl;
            entries.retain(|_, (at, _)| now.saturating_duration_since(*at) < ttl);
            entries.insert(key.to_owned(), (now, fresh.clone()));
        }
        // `guard` drops here (or wherever this future is cancelled), AFTER
        // the cache write, so a caller arriving in between finds the answer.
        drop(guard);
        fresh
    }
}

impl RepoSlugCache {
    /// As [`CanonicalRepoCache::snapshot`]: `now` and `detect` are injected so
    /// the TTL is testable without sleeping or shelling out to `git`.
    async fn slug_for<F, Fut>(&self, dir: &Path, now: Instant, detect: F) -> Option<String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Option<String>>,
    {
        self.lookup(dir, now, detect, |_| true).await
    }
}

/// TTL'd `directory → RepoProbe` cache for the cwd resolver — the same bound
/// as [`REPO_SLUGS`] for a burst of spawns into one checkout. A
/// [`RepoProbe::Failed`] is never cached: it is transient by definition.
static REPO_PROBES: once_cell::sync::Lazy<DirCache<RepoProbe>> =
    once_cell::sync::Lazy::new(|| DirCache::new(CACHE_TTL));

static REPO_SLUGS: once_cell::sync::Lazy<RepoSlugCache> =
    once_cell::sync::Lazy::new(|| RepoSlugCache::new(CACHE_TTL));

/// TTL'd `repo slug → GET /coord/repos/tenants answer` cache for the cwd
/// resolver: a burst of spawns into one checkout (~130 were observed during the
/// 2026-08-30 wedge) costs one coord read per repo per [`CACHE_TTL`], not one
/// per spawn. Only an ANSWER is kept ([`repo_tenants_cacheable`]) — an `Err`
/// (coord unreachable, a 503, a 403) is UNKNOWN and is asked again by the next
/// flight, the same rule [`REPO_PROBES`] applies to a failed `git` probe; the
/// cache's single flight bounds that to one [`REPO_TENANTS_HTTP_TIMEOUT`]-bound
/// read per burst.
type RepoTenantsResult = Result<RepoTenantsAnswer, RepoTenantsError>;

static REPO_TENANTS: once_cell::sync::Lazy<KeyCache<String, RepoTenantsResult>> =
    once_cell::sync::Lazy::new(|| KeyCache::new(CACHE_TTL));

/// What [`REPO_TENANTS`] keeps: an answer, never a failure.
fn repo_tenants_cacheable(r: &RepoTenantsResult) -> bool {
    r.is_ok()
}

/// The tenants-for-repo answer for `slug`, through [`REPO_TENANTS`].
pub async fn repo_tenants_for_slug(slug: &str) -> RepoTenantsResult {
    let owned = slug.to_string();
    REPO_TENANTS
        .lookup(
            slug,
            Instant::now(),
            || fetch_repo_tenants(owned),
            repo_tenants_cacheable,
        )
        .await
}

/// Read the canonical-repo map, refreshing through coord when the cache is
/// cold. `Err` is reserved for a genuine coord failure so callers can tell
/// "coord said no tenant" from "coord didn't answer".
pub async fn canonical_repos() -> Result<CanonicalRepos, String> {
    CANONICAL_REPOS
        .snapshot(Instant::now(), fetch_registered_repos)
        .await
}

/// Forget the cached canonical-repo snapshot, so the next read asks coord.
/// Called after registering a repo — the write changes the answer, and waiting
/// out the TTL would report the repo unregistered for up to a minute.
pub async fn invalidate_canonical_repos() {
    CANONICAL_REPOS.invalidate().await;
}

/// Is `slug` a repo coord has registered at all? Distinct from having a
/// tenant: the KEY set answers this, the value answers ownership.
///
/// `false` on a coord failure, matching the caller's degrade posture (an
/// unreachable coord must not raise a "repo not registered" alarm — it just
/// keeps quiet).
pub async fn is_repo_registered(slug: &str) -> bool {
    match canonical_repos().await {
        Ok(repos) => repos.contains_key(slug),
        Err(e) => {
            debug!("repo_tenant: failed to fetch registered repos: {e}");
            false
        }
    }
}

// ===========================================================================
// repo → tenant, as a CREDENTIAL DECISION
// ===========================================================================

/// Project one canonical-repo lookup into a [`TenantScope`]. Pure, so every
/// arm below is a unit test rather than a claim in a comment.
///
/// [`TenantScope::Device`] is unreachable from here **by construction**, and
/// that is a decision, not an omission: a work unit, a drift alarm and a commit
/// observation all HAVE an owning tenant, so "this route carries no tenancy"
/// is never a true statement about them. The honest answers are `Owned`,
/// `Unresolved` (coord did not answer, or the row carries no tenant — the owner
/// is genuinely UNKNOWN from here) and [`TenantScope::Unbacked`] (the owner is
/// KNOWN and this device cannot present it). The last distinction matters:
/// `Unresolved` lets D2 present the default binding on a single-bound device,
/// which is right when nobody knows the owner and wrong when the owner is known
/// to be someone else — that would file this repo's row under another tenant.
fn scope_from_lookup(
    repos: Result<&CanonicalRepos, &str>,
    slug: &str,
    device_is_bound_to: &dyn Fn(&Uuid) -> bool,
) -> TenantScope {
    let repos = match repos {
        Ok(r) => r,
        // Coord did not answer. UNKNOWN, never "no tenant".
        Err(_) => return TenantScope::Unresolved,
    };
    let Some(owners) = repos.get(slug) else {
        // Repo absent from coord's registry entirely.
        return TenantScope::Unresolved;
    };
    // A tenant_id coord served that will not parse is a shape we do not
    // understand, not an absence — and not something to skip past to the
    // parseable rows either.
    if !owners.malformed.is_empty() {
        return TenantScope::Unresolved;
    }
    match owners.tenants.as_slice() {
        // `Owned` ONLY for a tenant this device can present a credential
        // for. The registry is cross-tenant: a repo registered to a tenant
        // this device is not bound to must never be declared as that
        // tenant, because the bearer lookup would then find no slot and
        // the write would go out unauthenticated under a foreign tenant id.
        // UNKNOWN is the honest answer from where this device stands.
        [t] if device_is_bound_to(t) => TenantScope::Owned(*t),
        // The owner is POSITIVELY KNOWN (coord's registry said so) and this
        // device cannot present it: `TenantScope::Unbacked`, never
        // `Unresolved`. `Unresolved` would let D2's single-bound arm present
        // the DEFAULT binding's credential for this repo's row — a
        // cross-tenant presentation, which is the same class as the
        // cross-tenant declaration the `device_is_bound_to` arm above stops.
        [t] => TenantScope::Unbacked(*t),
        // Registered, `tenant_id IS NULL` — the state ALL FIVE live rows were
        // in when Phase 1 measured them. Coord answered honestly, and the
        // answer is "nobody has claimed this repo yet".
        [] => TenantScope::Unresolved,
        // Several owners. The map used to collapse these to the last row
        // served, which picked an owner nobody chose; a credential decision
        // must not guess between tenants. Narrow by what this device can
        // present: exactly one presentable owner is that owner; none means
        // every owner is KNOWN and foreign, so `Unbacked` (presents nothing —
        // `Unresolved` would let D2 present the default binding for a row whose
        // owners are known to be someone else); more than one is a genuine
        // ambiguity and stays `Unresolved`.
        several => {
            let mut bound = several.iter().filter(|t| device_is_bound_to(t));
            match (bound.next(), bound.next()) {
                (Some(t), None) => TenantScope::Owned(*t),
                (None, _) => TenantScope::Unbacked(several[0]),
                (Some(_), Some(_)) => TenantScope::Unresolved,
            }
        }
    }
}

/// Resolve the tenant that owns `slug` (an `owner/name` canonical repo) as a
/// credential decision.
pub async fn tenant_scope_for_repo_slug(slug: &str) -> TenantScope {
    let snapshot = canonical_repos().await;
    if let Err(e) = snapshot.as_ref() {
        debug!("repo_tenant: tenant_scope_for_repo_slug({slug}) — coord lookup failed: {e}");
    }
    scope_from_lookup(
        snapshot.as_ref().map_err(|e| e.as_str()),
        slug,
        &crate::auth::device_holds_usable_binding,
    )
}

/// The directory `git remote get-url origin` should run in for `path`.
///
/// A directory is its own answer; anything else (a plan's `source_path`, a
/// file that does not exist) resolves to its parent. `git -C` works from any
/// depth inside a checkout, so a subdirectory is fine.
fn repo_dir_for(path: &Path) -> Option<PathBuf> {
    if path.is_dir() {
        Some(path.to_path_buf())
    } else {
        path.parent().map(Path::to_path_buf)
    }
}

/// Resolve the tenant that owns whatever repo `path` lives in — the shape
/// every work-scoped caller actually holds (a plan's `source_path`, a scanned
/// canonical checkout, an install's `repo_path`, a watched repo).
///
/// Both hops are cached ([`RepoSlugCache`] for the `git` probe,
/// [`CanonicalRepoCache`] for the coord read), so a caller in a periodic loop
/// pays at most one of each per [`CACHE_TTL`] regardless of how many artifacts
/// it walks.
pub async fn tenant_scope_for_path(path: &Path) -> TenantScope {
    let Some(dir) = repo_dir_for(path) else {
        return TenantScope::Unresolved;
    };
    let probe_dir = dir.clone();
    let slug = REPO_SLUGS
        .slug_for(&dir, Instant::now(), move || async move {
            // `git remote get-url` shells out — keep it off the async runtime.
            crate::wedge_diagnostics::spawn_blocking_tracked(move || {
                detect_repo_slug(&probe_dir.to_string_lossy())
            })
            .await
            .ok()
            .flatten()
        })
        .await;
    match slug {
        Some(s) => tenant_scope_for_repo_slug(&s).await,
        // Not a git checkout, or `git` failed: we cannot even name the repo,
        // so we certainly cannot name its tenant.
        None => TenantScope::Unresolved,
    }
}

// ===========================================================================
// cwd → EXPECTED tenant, as an OBSERVATION (never a credential decision)
// ===========================================================================

/// The tenant the repo in a session's working directory belongs to — what a
/// coord answer is compared WITH (plan
/// `2026-09-20-a-sessions-tenant-follows-its-repo-and-every-coord-answer-names-its-tenant`
/// Phase 2).
///
/// Distinct from [`TenantScope`] on purpose. `TenantScope` answers "which
/// credential may this write present" (and adds the usable-binding gate on top
/// of ownership). This answers "whose project is this", from coord's
/// tenants-for-repo door (`GET /coord/repos/tenants`, plan Phase 4) — the
/// authoritative ownership read, scoped by coord to the tenants THIS DEVICE is
/// paired to. A repo owned only by a tenant the device is not paired to
/// therefore reads [`CwdTenant::RepoUnregistered`] ("no tenant of yours owns
/// it"), and the foreign tenant's id never reaches the runner: a device learns
/// nothing about tenants it is not paired to. Any answer such a session gets
/// still comes from one of the device's own tenants, which the verdict then
/// reports as unverified rather than agreeing.
///
/// **"Empty" and "could not look" never share an arm.** [`Self::NoRepo`] and
/// [`Self::RepoUnregistered`] are coord / git ANSWERING that there is nothing
/// to expect; [`Self::Unknown`] is every path on which nothing was established
/// (git failed or timed out, coord unreachable, a non-2xx, an unparseable body,
/// an unparseable tenant id). The old spawn-picker read collapsed all of them
/// into `Ok(None)`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(
    tag = "state",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum CwdTenant {
    /// The repo has exactly one owning tenant.
    Resolved {
        tenant_id: Uuid,
        /// The `owner/name` slug that was looked up.
        repo: String,
        /// Where the ownership fact came from ([`REPO_TENANTS_SOURCE`]).
        source: String,
        /// RFC 3339 time this resolution was made.
        observed_at: String,
    },
    /// The directory is not inside a git checkout: there is no repo to expect
    /// anything of.
    NoRepo,
    /// A checkout whose repo no tenant this device is paired to owns — coord's
    /// tenants-for-repo door answered `none` (unregistered, registered without
    /// an owner, or owned only by a tenant this device is not paired to), or
    /// the remote is not GitHub, which coord could never have registered.
    /// Coord ANSWERED; the answer is "nobody of yours".
    RepoUnregistered { repo: String },
    /// The repo is owned by more than one tenant this device is paired to.
    Several { repo: String, tenant_ids: Vec<Uuid> },
    /// Nothing could be established. UNKNOWN, never "no tenant".
    Unknown {
        reason: String,
        /// The failure may clear by itself (git timed out, coord unreachable,
        /// the budget ran out, coord served a tenant id we could not read):
        /// such an answer is retried later and never persisted. `false` for a
        /// standing fact (no workdir, a workdir that does not exist).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        transient: bool,
    },
}

impl CwdTenant {
    /// The `state` tag, for logs and the UI.
    pub fn state(&self) -> &'static str {
        match self {
            CwdTenant::Resolved { .. } => "resolved",
            CwdTenant::NoRepo => "no_repo",
            CwdTenant::RepoUnregistered { .. } => "repo_unregistered",
            CwdTenant::Several { .. } => "several",
            CwdTenant::Unknown { .. } => "unknown",
        }
    }

    /// A standing UNKNOWN (`transient: false`).
    pub fn unknown(reason: impl Into<String>) -> Self {
        CwdTenant::Unknown {
            reason: reason.into(),
            transient: false,
        }
    }

    /// An UNKNOWN that may clear by itself — see [`CwdTenant::Unknown`].
    pub fn unknown_transient(reason: impl Into<String>) -> Self {
        CwdTenant::Unknown {
            reason: reason.into(),
            transient: true,
        }
    }

    /// Is this an answer that must be retried rather than frozen?
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            CwdTenant::Unknown {
                transient: true,
                ..
            }
        )
    }
}

/// Overall budget for one [`cwd_tenant_for_path`]: the `git` probe plus the
/// (cached) tenants-for-repo read. It runs once per nonce mint and is awaited by at most
/// the session's first coord call, so it must be short; past it the answer is
/// [`CwdTenant::Unknown`], which is true.
pub const CWD_TENANT_BUDGET: Duration = Duration::from_secs(10);

/// The `git remote get-url origin` share of [`CWD_TENANT_BUDGET`].
const CWD_REMOTE_PROBE_BUDGET: Duration = Duration::from_secs(5);

/// A remote URL safe to show: any `user:password@` is dropped, so a token
/// embedded in an HTTPS remote never reaches a log line or a tool result.
fn display_remote(url: &str) -> String {
    // scp-style `user@host:path` FIRST: it has no `://`, and `url` would
    // otherwise happily parse `user:secret@host:path` as scheme `user` with an
    // opaque path, keeping the secret. Whatever precedes the `@` is dropped —
    // normally a bare user, but `user:secret@` is not unheard of.
    //
    // The userinfo ends at the FIRST `@`, and only when nothing before it is
    // a path (`/`): a later `@` belongs to the path (`host:org/x@v2`), and a
    // path-only remote (`host:org/x@v2` with no user) keeps its `@`.
    //
    // A real Windows path — a UNC share (`\\server\…`) or a drive letter
    // (`C:`, `C:\…`, `D:/…`) — is not an scp remote and carries no userinfo.
    // ONLY those exact shapes are exempt: a backslash elsewhere
    // (`https://u:p@host/a\b`, `user:tok@host:org\repo`) still goes through
    // redaction below.
    let bytes = url.as_bytes();
    let windows_path = !url.contains("://")
        && (url.starts_with("\\\\")
            || (bytes.len() >= 2
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && bytes.get(2).is_none_or(|b| *b == b'/' || *b == b'\\')));
    if windows_path {
        return url.to_string();
    }
    if !url.contains("://") {
        return match url.split_once('@') {
            Some((userinfo, host_path)) if !userinfo.contains('/') => host_path.to_string(),
            _ => url.to_string(),
        };
    }
    match url::Url::parse(url) {
        Ok(mut parsed) => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            // A query string or fragment can carry a token too.
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.to_string()
        }
        // Anything else that does not parse is shown as a class, never
        // verbatim.
        Err(_) => "an unparseable origin remote".to_string(),
    }
}

/// Project one repo probe and one tenants-for-repo answer into a
/// [`CwdTenant`]. Pure, so every arm is a unit test.
///
/// `answer` is the `GET /coord/repos/tenants` read for the probe's slug; it is
/// consulted only for [`RepoProbe::Slug`] (every other probe arm answers
/// without coord).
pub fn classify_cwd_tenant(
    probe: &RepoProbe,
    answer: Result<&RepoTenantsAnswer, &RepoTenantsError>,
    observed_at: &str,
) -> CwdTenant {
    let slug = match probe {
        RepoProbe::NotACheckout => return CwdTenant::NoRepo,
        RepoProbe::Failed(reason) => return CwdTenant::unknown_transient(reason.clone()),
        RepoProbe::NotGithub(url) => {
            return CwdTenant::RepoUnregistered {
                repo: format!("{} (not a GitHub remote)", display_remote(url)),
            }
        }
        RepoProbe::Slug(slug) => slug,
    };
    let answer = match answer {
        Ok(a) => a,
        // Coord did not answer (unreachable, a 403/503, a 404 from a coord that
        // predates the door, an unparseable body): UNKNOWN, never
        // "unregistered". A standing refusal is a standing UNKNOWN.
        Err(e) => {
            let reason = format!("coord tenants-for-repo unreadable: {}", e.reason);
            return if e.transient {
                CwdTenant::unknown_transient(reason)
            } else {
                CwdTenant::unknown(reason)
            };
        }
    };
    // Coord echoes its normalized spelling of what was asked. An answer for a
    // DIFFERENT repo establishes nothing about this one.
    if !answer.repo.eq_ignore_ascii_case(slug) {
        return CwdTenant::unknown_transient(format!(
            "coord tenants-for-repo answered for {} when asked about {slug}",
            answer.repo
        ));
    }
    match (answer.status, answer.tenants.as_slice()) {
        (RepoTenantsStatus::Resolved, [t]) => CwdTenant::Resolved {
            tenant_id: *t,
            repo: slug.clone(),
            source: REPO_TENANTS_SOURCE.to_string(),
            observed_at: observed_at.to_string(),
        },
        (RepoTenantsStatus::None, []) => CwdTenant::RepoUnregistered { repo: slug.clone() },
        (RepoTenantsStatus::Several, several) if several.len() >= 2 => CwdTenant::Several {
            repo: slug.clone(),
            tenant_ids: several.to_vec(),
        },
        // `parse_repo_tenants` refuses these shapes; a hand-built answer that
        // carries one is still not something to pick from.
        (status, tenants) => CwdTenant::unknown_transient(format!(
            "coord tenants-for-repo answer is inconsistent for {slug}: status {status:?} with {} \
             tenant(s)",
            tenants.len()
        )),
    }
}

/// Resolve the tenant the repo at `path` belongs to — bounded by
/// [`CWD_TENANT_BUDGET`], never blocking the async runtime (the `git` probe
/// runs on the blocking pool), and never throwing: every failure is an
/// [`CwdTenant::Unknown`] naming itself.
pub async fn cwd_tenant_for_path(path: &Path) -> CwdTenant {
    cwd_tenant_with(path, CWD_TENANT_BUDGET, |slug| async move {
        repo_tenants_for_slug(&slug).await
    })
    .await
}

/// [`cwd_tenant_for_path`] with the budget and the coord read injected, so the
/// timeout and the coord-failure arm are testable without a network. `fetch`
/// receives the probed slug.
async fn cwd_tenant_with<F, Fut>(path: &Path, budget: Duration, fetch: F) -> CwdTenant
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = RepoTenantsResult>,
{
    let resolve = async {
        // A session's workdir is a DIRECTORY. One that does not exist says
        // nothing about any repo — probing its parent would answer for a
        // different directory (and could name the enclosing checkout). It is
        // TRANSIENT: a worktree being materialised can appear a moment later.
        // The stat runs on the blocking pool like the probe (a wedged network
        // mount must not stall the runtime).
        let dir = path.to_path_buf();
        let stat_dir = dir.clone();
        let exists = crate::wedge_diagnostics::spawn_blocking_tracked(move || stat_dir.is_dir())
            .await
            .unwrap_or(false);
        if !exists {
            return CwdTenant::unknown_transient(format!(
                "workdir does not exist: {}",
                path.display()
            ));
        }
        let probe = REPO_PROBES
            .lookup(
                dir.as_path(),
                Instant::now(),
                || async {
                    let probe_dir = dir.clone();
                    match crate::wedge_diagnostics::spawn_blocking_tracked(move || {
                        probe_repo(&probe_dir.to_string_lossy(), CWD_REMOTE_PROBE_BUDGET)
                    })
                    .await
                    {
                        Ok(p) => p,
                        Err(e) => RepoProbe::Failed(format!("git probe did not complete: {e}")),
                    }
                },
                |p| !matches!(p, RepoProbe::Failed(_)),
            )
            .await;
        let observed_at = chrono::Utc::now().to_rfc3339();
        match &probe {
            // Only a slug needs coord at all.
            RepoProbe::Slug(slug) => {
                let answer = fetch(slug.clone()).await;
                classify_cwd_tenant(&probe, answer.as_ref(), &observed_at)
            }
            _ => classify_cwd_tenant(
                &probe,
                Err(&RepoTenantsError::not_consulted()),
                &observed_at,
            ),
        }
    };
    match tokio::time::timeout(budget, resolve).await {
        Ok(t) => t,
        Err(_) => CwdTenant::unknown_transient(format!(
            "repo→tenant resolution did not finish within {}s",
            budget.as_secs()
        )),
    }
}

/// Resolve a caller-named `owner/name` slug the same way — for the spawn
/// picker, which may be handed a slug instead of a directory.
pub async fn cwd_tenant_for_slug(slug: &str) -> CwdTenant {
    let observed_at = chrono::Utc::now().to_rfc3339();
    let answer = repo_tenants_for_slug(slug).await;
    classify_cwd_tenant(
        &RepoProbe::Slug(slug.to_string()),
        answer.as_ref(),
        &observed_at,
    )
}

#[cfg(test)]
mod tests {
    /// The pre-existing tests exercise the registry arms, not the binding gate:
    /// run them as a device bound to every tenant.
    fn scope_from_lookup_all_bound(
        repos: Result<&CanonicalRepos, &str>,
        slug: &str,
    ) -> TenantScope {
        super::scope_from_lookup(repos, slug, &|_| true)
    }

    #[test]
    fn a_repo_registered_to_a_tenant_this_device_is_not_bound_to_is_unresolved() {
        let mine = uuid::Uuid::from_bytes([0xA1; 16]);
        let theirs = uuid::Uuid::from_bytes([0xB2; 16]);
        let (mine_s, theirs_s) = (mine.to_string(), theirs.to_string());
        let m = map(&[
            ("acme/ours", Some(mine_s.as_str())),
            ("other/theirs", Some(theirs_s.as_str())),
        ]);
        let bound_to_mine_only = |t: &uuid::Uuid| *t == mine;
        assert_eq!(
            super::scope_from_lookup(Ok(&m), "acme/ours", &bound_to_mine_only),
            TenantScope::Owned(mine),
        );
        assert_eq!(
            super::scope_from_lookup(Ok(&m), "other/theirs", &bound_to_mine_only),
            TenantScope::Unbacked(theirs),
            "a registry answer naming a tenant this device cannot present must not become a \
             declared tenant: the body would claim it while the bearer found no slot. It must \
             also not be `Unresolved`, whose single-bound arm would present the DEFAULT \
             binding's credential for a repo owned by someone else"
        );
        // And therefore nothing is ever declared for it on the wire.
        assert_eq!(
            super::scope_from_lookup(Ok(&m), "other/theirs", &bound_to_mine_only).declared_tenant(),
            None
        );
    }

    #[test]
    fn a_non_github_remote_has_no_slug() {
        assert_eq!(parse_repo_slug("https://gitlab.com/acme/x.git"), None);
        assert_eq!(parse_repo_slug("git@gitlab.com:acme/x.git"), None);
        assert_eq!(parse_repo_slug("ssh://git@bitbucket.org/acme/x.git"), None);
        assert_eq!(
            parse_repo_slug("ssh://git@github.com/acme/x.git"),
            Some("acme/x".to_string())
        );
        assert_eq!(
            parse_repo_slug("https://GitHub.com/acme/x"),
            Some("acme/x".to_string())
        );
    }

    use super::*;

    #[test]
    fn canonical_repos_projects_repo_to_tenant() {
        let body = serde_json::json!({
            "canonical_repos": [
                { "repo": "acme/pizzeria", "tenant_id": "6b1f4b0e-0000-4000-8000-000000000001" },
                { "repo": "acme/unscoped", "tenant_id": serde_json::Value::Null },
                { "tenant_id": "6b1f4b0e-0000-4000-8000-000000000002" },
            ]
        });
        let map = parse_canonical_repos(&body).unwrap();
        // Tenant-scoped repo resolves.
        assert_eq!(
            map["acme/pizzeria"].tenants,
            vec![Uuid::parse_str("6b1f4b0e-0000-4000-8000-000000000001").unwrap()]
        );
        // Registered but unscoped: PRESENT as a key (so `is_repo_registered`
        // still says yes) with no tenant to infer.
        assert!(map.contains_key("acme/unscoped"));
        assert!(map["acme/unscoped"].tenants.is_empty());
        // An item with no `repo` is skipped entirely rather than keyed on "".
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn a_misshapen_canonical_repos_body_is_an_error_not_an_empty_registry() {
        // A 2xx in a shape we do not understand established nothing: it must
        // not read on as "every repo is unregistered".
        assert!(parse_canonical_repos(&serde_json::json!({})).is_err());
        assert!(parse_canonical_repos(&serde_json::json!({ "canonical_repos": "nope" })).is_err());
        // A genuinely empty registry is still an answer.
        assert!(
            parse_canonical_repos(&serde_json::json!({ "canonical_repos": [] }))
                .unwrap()
                .is_empty()
        );
        // A non-string tenant id is malformed, never "no owner".
        let m = parse_canonical_repos(&serde_json::json!({
            "canonical_repos": [{ "repo": "a/b", "tenant_id": 7 }]
        }))
        .unwrap();
        assert_eq!(m["a/b"].malformed, vec!["7".to_string()]);
        assert_eq!(
            super::scope_from_lookup(Ok(&m), "a/b", &|_| true),
            TenantScope::Unresolved
        );
    }

    #[test]
    fn an_scp_remote_never_shows_what_precedes_the_at() {
        let t = classify_cwd_tenant(
            &RepoProbe::NotGithub("me:s3cret@gitlab.example:acme/x.git".into()),
            Err(&RepoTenantsError::not_consulted()),
            "t0",
        );
        match t {
            CwdTenant::RepoUnregistered { repo } => {
                assert!(!repo.contains("s3cret"), "{repo}");
                assert!(repo.starts_with("gitlab.example:acme/x.git"), "{repo}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parse_https_url() {
        assert_eq!(
            parse_repo_slug("https://github.com/acme/widget.git"),
            Some("acme/widget".to_string())
        );
    }

    #[test]
    fn parse_https_url_no_git_suffix() {
        assert_eq!(
            parse_repo_slug("https://github.com/acme/widget"),
            Some("acme/widget".to_string())
        );
    }

    #[test]
    fn parse_ssh_url() {
        assert_eq!(
            parse_repo_slug("git@github.com:acme/widget.git"),
            Some("acme/widget".to_string())
        );
    }

    #[test]
    fn parse_ssh_url_no_git_suffix() {
        assert_eq!(
            parse_repo_slug("git@github.com:acme/widget"),
            Some("acme/widget".to_string())
        );
    }

    #[test]
    fn parse_empty_url() {
        assert_eq!(parse_repo_slug(""), None);
    }

    #[test]
    fn parse_garbage() {
        assert_eq!(parse_repo_slug("not-a-url"), None);
    }

    // ---- repo → TenantScope -------------------------------------------

    /// Build a registry the way [`parse_canonical_repos`] would from these
    /// rows — so a repo named twice accumulates, exactly as on the wire.
    fn map(pairs: &[(&str, Option<&str>)]) -> CanonicalRepos {
        let rows: Vec<serde_json::Value> = pairs
            .iter()
            .map(|(r, t)| serde_json::json!({ "repo": r, "tenant_id": t }))
            .collect();
        parse_canonical_repos(&serde_json::json!({ "canonical_repos": rows })).unwrap()
    }

    const T1: &str = "6b1f4b0e-0000-4000-8000-000000000001";

    /// The only arm that may name a tenant.
    #[test]
    fn a_tenant_scoped_repo_resolves_to_owned() {
        let m = map(&[("acme/pizzeria", Some(T1))]);
        assert_eq!(
            scope_from_lookup_all_bound(Ok(&m), "acme/pizzeria"),
            TenantScope::Owned(Uuid::parse_str(T1).unwrap())
        );
    }

    /// `tenant_id IS NULL` — the state ALL FIVE live rows were in on
    /// 2026-08-30. Coord answered; nobody owns the repo.
    #[test]
    fn a_null_tenant_row_is_unresolved_not_device() {
        let m = map(&[("acme/unscoped", None)]);
        assert_eq!(
            scope_from_lookup_all_bound(Ok(&m), "acme/unscoped"),
            TenantScope::Unresolved
        );
    }

    /// A repo coord has never heard of.
    #[test]
    fn an_absent_repo_is_unresolved() {
        let m = map(&[("acme/other", Some(T1))]);
        assert_eq!(
            scope_from_lookup_all_bound(Ok(&m), "acme/missing"),
            TenantScope::Unresolved
        );
    }

    /// The absence-is-not-zero arm, and the reason this returns a
    /// `TenantScope` instead of an `Option<Uuid>`: a coord failure must NEVER
    /// read as "this repo has no tenant", because that reads on to "present
    /// the default binding's credential".
    #[test]
    fn a_coord_failure_is_unresolved_and_not_a_missing_tenant() {
        assert_eq!(
            scope_from_lookup_all_bound(Err("GET /coord/canonical-repos returned 503"), "acme/x"),
            TenantScope::Unresolved
        );
    }

    /// A served `tenant_id` that will not parse is a shape we do not
    /// understand — still not an absence, and still never a guessed owner.
    #[test]
    fn an_unparseable_tenant_id_is_unresolved() {
        let m = map(&[("acme/bad", Some("not-a-uuid"))]);
        assert_eq!(
            scope_from_lookup_all_bound(Ok(&m), "acme/bad"),
            TenantScope::Unresolved
        );
    }

    /// `Device` is unreachable from a repo lookup BY CONSTRUCTION. A
    /// work-scoped row always has an owning tenant, so `Device` — "this route
    /// carries no tenancy" — would be a false statement about it, and it is
    /// the one variant that suppresses D2's degrade on a multi-bound device.
    #[test]
    fn a_repo_lookup_never_yields_device() {
        let m = map(&[
            ("a/owned", Some(T1)),
            ("a/null", None),
            ("a/bad", Some("nope")),
        ]);
        for slug in ["a/owned", "a/null", "a/bad", "a/absent"] {
            assert_ne!(
                scope_from_lookup_all_bound(Ok(&m), slug),
                TenantScope::Device,
                "{slug} must not classify as Device"
            );
            assert_ne!(
                scope_from_lookup_all_bound(Err("boom"), slug),
                TenantScope::Device,
                "{slug} must not classify as Device on a coord failure"
            );
        }
    }

    // ---- the caches, driven by an INJECTED clock ---------------------------
    //
    // No test here sleeps. `Instant` is `Add<Duration>`, so a single `t0` plus
    // an offset is a complete, deterministic clock.

    /// The adapter's requirement, stated as a test: many reads inside one TTL
    /// window cost ONE coord lookup — including the reads that miss, which is
    /// what makes today's all-NULL corpus survivable at hundreds of plans a
    /// cycle.
    #[tokio::test]
    async fn the_snapshot_serves_hits_and_misses_from_one_lookup() {
        let cache = CanonicalRepoCache::new(Duration::from_secs(60));
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetch = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(map(&[("a/owned", Some(T1)), ("a/null", None)])) }
        };

        let t0 = Instant::now();
        for offset in [0u64, 1, 30, 59] {
            let snap = cache
                .snapshot(t0 + Duration::from_secs(offset), fetch)
                .await
                .unwrap();
            assert!(snap.contains_key("a/owned"));
            // The NEGATIVE answers come from the same snapshot: a NULL-tenant
            // repo and an absent repo both resolve with no extra lookup.
            assert!(snap["a/null"].tenants.is_empty());
            assert!(!snap.contains_key("a/absent"));
        }
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "four reads inside the TTL must cost exactly one coord lookup"
        );
    }

    /// The TTL is what lets a repo that GAINS a tenant be picked up without
    /// restarting the runner — the whole reason the cache is not permanent.
    #[tokio::test]
    async fn the_snapshot_expires_so_a_new_owner_is_picked_up() {
        let cache = CanonicalRepoCache::new(Duration::from_secs(60));
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let t0 = Instant::now();

        let first = cache
            .snapshot(t0, || {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Ok(map(&[("a/repo", None)])) }
            })
            .await
            .unwrap();
        assert_eq!(
            scope_from_lookup_all_bound(Ok(&first), "a/repo"),
            TenantScope::Unresolved
        );

        // Still inside the window: the stale NULL answer stands.
        let stale = cache
            .snapshot(t0 + Duration::from_secs(59), || {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Ok(map(&[("a/repo", Some(T1))])) }
            })
            .await
            .unwrap();
        assert_eq!(
            scope_from_lookup_all_bound(Ok(&stale), "a/repo"),
            TenantScope::Unresolved
        );

        // Past it: coord is asked again and the repo now resolves.
        let fresh = cache
            .snapshot(t0 + Duration::from_secs(60), || {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Ok(map(&[("a/repo", Some(T1))])) }
            })
            .await
            .unwrap();
        assert_eq!(
            scope_from_lookup_all_bound(Ok(&fresh), "a/repo"),
            TenantScope::Owned(Uuid::parse_str(T1).unwrap())
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A coord outage must also cost one lookup per window, not one per plan —
    /// otherwise a single cycle becomes hundreds of ten-second timeouts. The
    /// cached failure still reads as `Unresolved`, never as "no tenant".
    #[tokio::test]
    async fn a_failed_lookup_is_cached_and_still_reads_as_unresolved() {
        let cache = CanonicalRepoCache::new(Duration::from_secs(60));
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetch = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Err("GET /coord/canonical-repos returned 503".to_string()) }
        };
        let t0 = Instant::now();
        for offset in [0u64, 5, 59] {
            let snap = cache
                .snapshot(t0 + Duration::from_secs(offset), fetch)
                .await;
            assert_eq!(
                scope_from_lookup_all_bound(snap.as_ref().map_err(|e| e.as_str()), "a/repo"),
                TenantScope::Unresolved
            );
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A registration write must be visible immediately, not up to a TTL later
    /// — `register_repo_with_coord` invalidates for exactly this.
    #[tokio::test]
    async fn invalidate_forces_the_next_read_to_refetch() {
        let cache = CanonicalRepoCache::new(Duration::from_secs(60));
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let fetch = || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(map(&[("a/repo", None)])) }
        };
        let t0 = Instant::now();
        let _ = cache.snapshot(t0, fetch).await;
        cache.invalidate().await;
        let _ = cache.snapshot(t0, fetch).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// The slug cache bounds the OTHER hop: one `git remote` probe per
    /// directory per window, with the "not a checkout" answer cached too.
    #[tokio::test]
    async fn the_slug_cache_probes_once_per_dir_per_window() {
        let cache = RepoSlugCache::new(Duration::from_secs(60));
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let probe = |answer: Option<&'static str>| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { answer.map(String::from) }
        };
        let t0 = Instant::now();
        let plans = Path::new("/w/qontinui-dev-notes/plans");
        let other = Path::new("/w/not-a-repo");

        for offset in [0u64, 30, 59] {
            assert_eq!(
                cache
                    .slug_for(plans, t0 + Duration::from_secs(offset), || probe(Some(
                        "qontinui/qontinui-dev-notes"
                    )))
                    .await
                    .as_deref(),
                Some("qontinui/qontinui-dev-notes")
            );
            // A negative answer is cached as well — a non-checkout directory
            // must not re-fork `git` on every artifact under it.
            assert_eq!(
                cache
                    .slug_for(other, t0 + Duration::from_secs(offset), || probe(None))
                    .await,
                None
            );
        }
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "one probe per directory, positive and negative alike"
        );

        // Past the TTL both directories are probed again.
        let _ = cache
            .slug_for(plans, t0 + Duration::from_secs(60), || probe(Some("a/b")))
            .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// The negative fast path: a directory with no `.git` anywhere above it
    /// cannot be a checkout, so `detect_repo_slug` must answer without forking
    /// `git`. Asserted through the public fn — a tempdir under the system temp
    /// root has no repository ancestor.
    #[test]
    fn a_directory_with_no_git_ancestor_needs_no_git_process() {
        let d = tempfile::tempdir().unwrap();
        assert!(!has_git_ancestor(d.path()));
        assert_eq!(detect_repo_slug(&d.path().display().to_string()), None);
        // A `.git` FILE counts, not just a directory: that is the shape every
        // linked worktree has, and the runner is full of those.
        std::fs::write(d.path().join(".git"), "gitdir: /elsewhere").unwrap();
        assert!(has_git_ancestor(d.path()));
        // And it is inherited downward, the way git's own discovery walk is.
        let nested = d.path().join("plans");
        std::fs::create_dir(&nested).unwrap();
        assert!(has_git_ancestor(&nested));
    }

    /// A file path resolves through its parent directory; a directory is its
    /// own answer. This is what lets a plan's `source_path` be handed in raw.
    #[test]
    fn repo_dir_for_walks_up_from_a_file() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let file = dir.join("2026-01-01-plan.md");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(repo_dir_for(dir).as_deref(), Some(dir));
        assert_eq!(repo_dir_for(&file).as_deref(), Some(dir));
        // A path that does not exist is treated as a file: its parent is the
        // best guess, and a wrong guess costs an `Unresolved`, not a bad slot.
        assert_eq!(
            repo_dir_for(&dir.join("nope/plan.md")).as_deref(),
            Some(dir.join("nope").as_path())
        );
        // An empty path is neither a directory nor has a parent: nothing to
        // probe, so the caller gets `Unresolved` rather than a probe of `.`.
        assert_eq!(repo_dir_for(Path::new("")), None);
    }

    // ---- several owners, and cwd → CwdTenant ------------------------------

    const T2: &str = "6b1f4b0e-0000-4000-8000-000000000002";

    /// A repo served on two rows keeps BOTH owners — it used to collapse to
    /// the last row, a silent pick among tenants.
    #[test]
    fn several_owners_are_representable_and_never_collapse() {
        let m = map(&[("acme/shared", Some(T1)), ("acme/shared", Some(T2))]);
        assert_eq!(
            m["acme/shared"].tenants,
            vec![Uuid::parse_str(T1).unwrap(), Uuid::parse_str(T2).unwrap()]
        );
        // A duplicate of the same owner is one owner, not two.
        let dup = map(&[("acme/x", Some(T1)), ("acme/x", Some(T1))]);
        assert_eq!(dup["acme/x"].tenants.len(), 1);
    }

    /// The credential decision keeps treating ambiguity as ambiguity: several
    /// owners are `Unresolved`, never whichever row came last.
    #[test]
    fn several_owners_are_unresolved_as_a_credential_decision() {
        let m = map(&[("acme/shared", Some(T1)), ("acme/shared", Some(T2))]);
        assert_eq!(
            scope_from_lookup_all_bound(Ok(&m), "acme/shared"),
            TenantScope::Unresolved
        );
    }

    /// Several owners narrowed by what this device can present: exactly one
    /// presentable owner is that owner, and none is `Unbacked` — never the
    /// `Unresolved` that would let D2 present the default binding for a row
    /// whose owners are all known and foreign.
    #[test]
    fn several_owners_narrow_to_the_presentable_one() {
        let m = map(&[("acme/shared", Some(T1)), ("acme/shared", Some(T2))]);
        let t1 = Uuid::parse_str(T1).unwrap();
        let only_t1 = move |t: &Uuid| *t == t1;
        assert_eq!(
            scope_from_lookup(Ok(&m), "acme/shared", &only_t1),
            TenantScope::Owned(t1)
        );
        assert!(matches!(
            scope_from_lookup(Ok(&m), "acme/shared", &|_| false),
            TenantScope::Unbacked(_)
        ));
    }

    fn slug(s: &str) -> RepoProbe {
        RepoProbe::Slug(s.to_string())
    }

    /// A `GET /coord/repos/tenants` 200 body exactly as coord's `render_body`
    /// builds it (`repo_tenants_read.rs`).
    fn repo_tenants_body(repo: &str, status: &str, ids: &[&str]) -> serde_json::Value {
        let tenants: Vec<serde_json::Value> = ids
            .iter()
            .map(|t| serde_json::json!({ "tenant_id": t, "tenant_slug": "acme", "role": "owner" }))
            .collect();
        serde_json::json!({
            "repo": repo,
            "status": status,
            "tenants": tenants,
            "scope": "device_bindings",
            "source": "coord.tenant_repos",
            "observed_at": "2026-10-11T10:00:00+00:00",
        })
    }

    fn answer(repo: &str, status: &str, ids: &[&str]) -> RepoTenantsAnswer {
        parse_repo_tenants(&repo_tenants_body(repo, status, ids)).unwrap()
    }

    #[test]
    fn repo_tenants_body_parses_for_each_status() {
        let one = answer("acme/pizzeria", "resolved", &[T1]);
        assert_eq!(one.status, RepoTenantsStatus::Resolved);
        assert_eq!(one.tenants, vec![Uuid::parse_str(T1).unwrap()]);
        let none = answer("acme/pizzeria", "none", &[]);
        assert_eq!(none.status, RepoTenantsStatus::None);
        assert!(none.tenants.is_empty());
        let several = answer("acme/shared", "several", &[T1, T2]);
        assert_eq!(several.status, RepoTenantsStatus::Several);
        assert_eq!(
            several.tenants,
            vec![Uuid::parse_str(T1).unwrap(), Uuid::parse_str(T2).unwrap()]
        );
        // A null slug and role (coord could not read them) are not a refusal.
        let nulls = serde_json::json!({
            "repo": "a/b", "status": "resolved",
            "tenants": [{ "tenant_id": T1, "tenant_slug": null, "role": null }],
        });
        assert!(parse_repo_tenants(&nulls).is_ok());
    }

    /// A 2xx in a shape we do not understand established nothing: never an
    /// empty answer that would read on as "no tenant owns this".
    #[test]
    fn a_misshapen_repo_tenants_body_is_an_error_not_none() {
        let ok = repo_tenants_body("a/b", "resolved", &[T1]);
        let mut cases = Vec::new();
        for key in ["repo", "status", "tenants"] {
            let mut b = ok.clone();
            b.as_object_mut().unwrap().remove(key);
            cases.push((format!("missing {key}"), b));
        }
        cases.push((
            "unknown status".into(),
            repo_tenants_body("a/b", "maybe", &[T1]),
        ));
        cases.push((
            "unparseable tenant id".into(),
            repo_tenants_body("a/b", "resolved", &["nope"]),
        ));
        cases.push((
            "resolved with two tenants".into(),
            repo_tenants_body("a/b", "resolved", &[T1, T2]),
        ));
        cases.push((
            "none with a tenant".into(),
            repo_tenants_body("a/b", "none", &[T1]),
        ));
        cases.push((
            "several with one tenant".into(),
            repo_tenants_body("a/b", "several", &[T1]),
        ));
        cases.push((
            "several that is one tenant twice".into(),
            repo_tenants_body("a/b", "several", &[T1, T1]),
        ));
        for (what, body) in cases {
            assert!(
                parse_repo_tenants(&body).is_err(),
                "{what} must be an error"
            );
        }
    }

    /// Every non-2xx is UNKNOWN with its typed code — and a 404 names the
    /// predating coord rather than reading as "no tenant".
    #[test]
    fn a_refused_repo_tenants_read_names_its_code() {
        let e = repo_tenants_refusal(
            503,
            &serde_json::json!({ "error": "tenant_repos_unavailable" }),
        );
        assert!(
            e.contains("503") && e.contains("tenant_repos_unavailable"),
            "{e}"
        );
        let e = repo_tenants_refusal(
            403,
            &serde_json::json!({ "error": "unproven_device_principal" }),
        );
        assert!(e.contains("unproven_device_principal"), "{e}");
        let e = repo_tenants_refusal(404, &serde_json::Value::Null);
        assert!(e.contains("predates"), "{e}");
        let e = repo_tenants_refusal(500, &serde_json::Value::Null);
        assert!(e.contains("500"), "{e}");
    }

    #[test]
    fn a_resolved_answer_classifies_as_resolved_from_tenant_repos() {
        let a = answer("acme/pizzeria", "resolved", &[T1]);
        assert_eq!(
            classify_cwd_tenant(&slug("acme/pizzeria"), Ok(&a), "t0"),
            CwdTenant::Resolved {
                tenant_id: Uuid::parse_str(T1).unwrap(),
                repo: "acme/pizzeria".to_string(),
                source: REPO_TENANTS_SOURCE.to_string(),
                observed_at: "t0".to_string(),
            }
        );
        // coord echoes its lowercase normalization; the asked spelling is kept.
        let a = answer("acme/pizzeria", "resolved", &[T1]);
        assert!(matches!(
            classify_cwd_tenant(&slug("Acme/Pizzeria"), Ok(&a), "t0"),
            CwdTenant::Resolved { repo, .. } if repo == "Acme/Pizzeria"
        ));
    }

    #[test]
    fn several_owners_classify_as_several_with_every_id() {
        let a = answer("acme/shared", "several", &[T1, T2]);
        assert_eq!(
            classify_cwd_tenant(&slug("acme/shared"), Ok(&a), "t0"),
            CwdTenant::Several {
                repo: "acme/shared".to_string(),
                tenant_ids: vec![Uuid::parse_str(T1).unwrap(), Uuid::parse_str(T2).unwrap()],
            }
        );
    }

    /// `none` covers unregistered, unowned and foreign-owned alike: coord
    /// answered "no tenant of yours".
    #[test]
    fn a_none_answer_is_unregistered() {
        let a = answer("acme/absent", "none", &[]);
        assert_eq!(
            classify_cwd_tenant(&slug("acme/absent"), Ok(&a), "t0"),
            CwdTenant::RepoUnregistered {
                repo: "acme/absent".to_string()
            }
        );
    }

    /// THE acceptance arm: coord unreachable is UNKNOWN, never
    /// "unregistered" — the two used to render identically.
    #[test]
    fn a_coord_failure_is_unknown_not_unregistered() {
        for (err, transient) in [
            ("GET /coord/repos/tenants: connection refused", true),
            (
                "GET /coord/repos/tenants returned 503 (tenant_repos_unavailable)",
                true,
            ),
            (
                "GET /coord/repos/tenants returned 404 — this coord predates the tenants-for-repo door",
                false,
            ),
        ] {
            let e = RepoTenantsError {
                reason: err.to_string(),
                transient,
            };
            match classify_cwd_tenant(&slug("acme/pizzeria"), Err(&e), "t0") {
                CwdTenant::Unknown {
                    reason,
                    transient: got,
                } => {
                    assert!(reason.contains(err), "{reason}");
                    assert_eq!(got, transient, "transience is carried through: {err}");
                }
                other => panic!("coord failure must be Unknown, got {other:?}"),
            }
        }
    }

    /// Only a refused repo spelling (400) is a STANDING unknown. A 403 is a
    /// fact about the current credential and a 404 about the current coord
    /// build: both can clear, so both stay transient and are never frozen.
    #[test]
    fn standing_refusals_are_not_transient() {
        assert!(repo_tenants_status_is_standing(400));
        for status in [401u16, 403, 404, 429, 500, 502, 503, 504] {
            assert!(
                !repo_tenants_status_is_standing(status),
                "{status} must stay transient"
            );
        }
    }

    /// The pin the review asked for, end to end through the classifier: a
    /// 403 (bootstrap credential) and a 404 (older coord) read as TRANSIENT
    /// unknowns, so nothing freezes or persists them.
    #[test]
    fn a_403_and_a_404_classify_as_transient_unknowns() {
        for (status, code) in [
            (
                403u16,
                serde_json::json!({ "error": "unproven_device_principal" }),
            ),
            (
                403u16,
                serde_json::json!({ "error": "no_device_principal" }),
            ),
            (404u16, serde_json::Value::Null),
        ] {
            let e = RepoTenantsError {
                reason: repo_tenants_refusal(status, &code),
                transient: !repo_tenants_status_is_standing(status),
            };
            let t = classify_cwd_tenant(&slug("acme/pizzeria"), Err(&e), "t0");
            assert!(t.is_transient(), "{status} {code}: {t:?}");
        }
    }

    /// An answer for a different repo establishes nothing about this one, and
    /// an answer whose count contradicts its status is not picked from.
    #[test]
    fn a_mismatched_or_inconsistent_answer_is_unknown() {
        let other = answer("acme/other", "resolved", &[T1]);
        assert!(matches!(
            classify_cwd_tenant(&slug("acme/pizzeria"), Ok(&other), "t0"),
            CwdTenant::Unknown { .. }
        ));
        let hand_built = RepoTenantsAnswer {
            repo: "acme/pizzeria".into(),
            status: RepoTenantsStatus::Resolved,
            tenants: vec![Uuid::parse_str(T1).unwrap(), Uuid::parse_str(T2).unwrap()],
        };
        assert!(matches!(
            classify_cwd_tenant(&slug("acme/pizzeria"), Ok(&hand_built), "t0"),
            CwdTenant::Unknown { .. }
        ));
    }

    #[test]
    fn git_failure_is_unknown_and_no_checkout_is_no_repo() {
        assert_eq!(
            classify_cwd_tenant(
                &RepoProbe::NotACheckout,
                Err(&RepoTenantsError::not_consulted()),
                "t0"
            ),
            CwdTenant::NoRepo
        );
        assert!(matches!(
            classify_cwd_tenant(
                &RepoProbe::Failed("timed out".into()),
                Err(&RepoTenantsError::not_consulted()),
                "t0"
            ),
            CwdTenant::Unknown { .. }
        ));
    }

    /// A non-GitHub remote cannot be in coord's registry, and its display
    /// never carries an embedded credential.
    #[test]
    fn a_non_github_remote_is_unregistered_and_redacted() {
        let t = classify_cwd_tenant(
            &RepoProbe::NotGithub("https://user:s3cret@gitlab.com/acme/x.git".into()),
            Err(&RepoTenantsError::not_consulted()),
            "t0",
        );
        match t {
            CwdTenant::RepoUnregistered { repo } => {
                assert!(!repo.contains("s3cret"), "{repo}");
                assert!(repo.contains("gitlab.com/acme/x.git"), "{repo}");
            }
            other => panic!("expected RepoUnregistered, got {other:?}"),
        }
    }

    /// End to end through the async resolver: a real checkout whose origin is
    /// a GitHub slug, with coord UNREACHABLE, is Unknown — not unregistered.
    /// A fresh checkout whose origin is `github.com/acme/pizzeria`, or `None`
    /// when this box has no `git` (the classifier tests still pin every arm).
    fn github_checkout() -> Option<tempfile::TempDir> {
        let d = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(d.path())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        (run(&["init", "-q"])
            && run(&[
                "remote",
                "add",
                "origin",
                "https://github.com/acme/pizzeria.git",
            ]))
        .then_some(d)
    }

    #[tokio::test]
    async fn the_resolver_reports_coord_unreachable_as_unknown() {
        let Some(d) = github_checkout() else { return };
        let t = cwd_tenant_with(d.path(), Duration::from_secs(10), |_| async {
            Err(RepoTenantsError::transient(
                "GET /coord/repos/tenants: connection refused",
            ))
        })
        .await;
        assert!(
            matches!(&t, CwdTenant::Unknown { reason, .. } if reason.contains("connection refused")),
            "{t:?}"
        );

        // And the same checkout with coord answering resolves.
        // The resolver asks coord about the probed slug.
        let t = cwd_tenant_with(d.path(), Duration::from_secs(10), |slug| async move {
            assert_eq!(slug, "acme/pizzeria");
            Ok(answer("acme/pizzeria", "resolved", &[T1]))
        })
        .await;
        assert!(
            matches!(&t, CwdTenant::Resolved { source, .. } if source == REPO_TENANTS_SOURCE),
            "{t:?}"
        );
        // A `none` from the door is unregistered, end to end.
        let t = cwd_tenant_with(d.path(), Duration::from_secs(10), |_| async {
            Ok(answer("acme/pizzeria", "none", &[]))
        })
        .await;
        assert!(matches!(t, CwdTenant::RepoUnregistered { .. }), "{t:?}");
    }

    #[tokio::test]
    async fn the_resolver_is_bounded() {
        let Some(d) = github_checkout() else { return };
        // A stalled coord read must end as Unknown inside the budget.
        let t = cwd_tenant_with(d.path(), Duration::from_millis(1500), |_| async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(answer("acme/pizzeria", "none", &[]))
        })
        .await;
        assert!(
            matches!(&t, CwdTenant::Unknown { reason, .. } if reason.contains("did not finish")),
            "{t:?}"
        );
    }

    /// A workdir that does not exist says nothing about any repo — it must
    /// not be answered from its parent (which could be a checkout).
    #[tokio::test]
    async fn a_nonexistent_workdir_is_unknown_not_its_parent() {
        let Some(d) = github_checkout() else { return };
        let gone = d.path().join("deleted-subdir");
        let t = cwd_tenant_with(&gone, Duration::from_secs(5), |_| async {
            Err(RepoTenantsError::transient("must not be asked"))
        })
        .await;
        assert!(
            matches!(&t, CwdTenant::Unknown { reason, transient: true }
                if reason.contains("does not exist")),
            "{t:?}"
        );
    }

    #[test]
    fn the_coord_read_times_out_inside_the_resolver_budget() {
        assert!(REPO_TENANTS_HTTP_TIMEOUT + CWD_REMOTE_PROBE_BUDGET < CWD_TENANT_BUDGET);
    }

    /// A cold burst of concurrent reads costs ONE coord fetch.
    #[tokio::test]
    async fn concurrent_snapshot_refreshes_are_single_flight() {
        let cache = std::sync::Arc::new(CanonicalRepoCache::new(Duration::from_secs(60)));
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let now = Instant::now();
        let mut joins = Vec::new();
        for _ in 0..8 {
            let (cache, calls) = (cache.clone(), calls.clone());
            joins.push(tokio::spawn(async move {
                cache
                    .snapshot(now, || async move {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        Ok(map(&[("a/b", Some(T1))]))
                    })
                    .await
            }));
        }
        for j in joins {
            assert!(j.await.unwrap().unwrap().contains_key("a/b"));
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// The probe cache keeps answers but never a transient failure.
    #[tokio::test]
    async fn the_probe_cache_never_keeps_a_failure() {
        let cache: DirCache<RepoProbe> = DirCache::new(Duration::from_secs(60));
        let dir = Path::new("/w/repo");
        let now = Instant::now();
        let failed = cache
            .lookup(
                dir,
                now,
                || async { RepoProbe::Failed("timed out".into()) },
                |p| !matches!(p, RepoProbe::Failed(_)),
            )
            .await;
        assert!(matches!(failed, RepoProbe::Failed(_)));
        let got = cache
            .lookup(
                dir,
                now,
                || async { RepoProbe::Slug("a/b".into()) },
                |p| !matches!(p, RepoProbe::Failed(_)),
            )
            .await;
        assert_eq!(
            got,
            RepoProbe::Slug("a/b".into()),
            "the failure was not cached"
        );
        let cached = cache
            .lookup(dir, now, || async { RepoProbe::NotACheckout }, |_| true)
            .await;
        assert_eq!(
            cached,
            RepoProbe::Slug("a/b".into()),
            "the answer was cached"
        );
    }

    /// The per-repo tenants cache keeps an answer for its TTL (one coord read
    /// per repo for a burst of spawns) but never an `Err`: a coord failure is
    /// UNKNOWN and the next caller asks again.
    #[tokio::test]
    async fn the_repo_tenants_cache_keeps_answers_never_failures() {
        let cache: KeyCache<String, RepoTenantsResult> = KeyCache::new(Duration::from_secs(60));
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let now = Instant::now();
        // The PRODUCTION predicate, so a regression in it fails here.
        let ok = repo_tenants_cacheable;
        let fetch = |out: RepoTenantsResult| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { out }
        };
        let got = cache
            .lookup(
                "acme/x",
                now,
                || fetch(Err(RepoTenantsError::transient("503"))),
                ok,
            )
            .await;
        assert!(got.is_err());
        let got = cache
            .lookup(
                "acme/x",
                now,
                || fetch(Ok(answer("acme/x", "resolved", &[T1]))),
                ok,
            )
            .await;
        assert!(got.is_ok(), "the failure was not cached");
        let got = cache
            .lookup(
                "acme/x",
                now + Duration::from_secs(59),
                || fetch(Err(RepoTenantsError::transient("x"))),
                ok,
            )
            .await;
        assert!(got.is_ok(), "the answer was cached for the TTL");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let _ = cache
            .lookup(
                "acme/x",
                now + Duration::from_secs(60),
                || fetch(Err(RepoTenantsError::transient("x"))),
                ok,
            )
            .await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "past the TTL coord is asked again"
        );
    }

    /// A cold burst of concurrent lookups for one repo runs ONE fetch, and
    /// every caller gets that fetch's result — a failure included, which is
    /// what bounds a coord outage to one read per burst.
    #[tokio::test]
    async fn concurrent_cold_repo_tenants_lookups_are_single_flight() {
        for outcome in [
            Ok(answer("acme/x", "resolved", &[T1])),
            Err(RepoTenantsError::transient("coord unreachable")),
        ] {
            let cache = std::sync::Arc::new(KeyCache::<String, RepoTenantsResult>::new(
                Duration::from_secs(60),
            ));
            let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let now = Instant::now();
            let mut joins = Vec::new();
            for _ in 0..8 {
                let (cache, calls, outcome) = (cache.clone(), calls.clone(), outcome.clone());
                joins.push(tokio::spawn(async move {
                    cache
                        .lookup(
                            "acme/x",
                            now,
                            || async move {
                                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                outcome
                            },
                            repo_tenants_cacheable,
                        )
                        .await
                }));
            }
            for j in joins {
                assert_eq!(j.await.unwrap(), outcome);
            }
            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "one fetch for the whole burst ({outcome:?})"
            );
            assert!(
                cache.inflight.lock().unwrap().is_empty(),
                "the finished flight is removed"
            );
        }
    }

    /// A sole caller cancelled mid-fetch (its budget ran out) leaves no
    /// flight behind: the entry is removed by the guard, and the next lookup
    /// fetches afresh instead of joining an abandoned or stale flight.
    #[tokio::test]
    async fn a_cancelled_flight_is_removed_and_the_next_lookup_refetches() {
        let cache: KeyCache<String, RepoTenantsResult> = KeyCache::new(Duration::from_secs(60));
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let now = Instant::now();
        let timed_out = tokio::time::timeout(
            Duration::from_millis(50),
            cache.lookup(
                "acme/x",
                now,
                || async {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok(answer("acme/x", "none", &[]))
                },
                repo_tenants_cacheable,
            ),
        )
        .await;
        assert!(timed_out.is_err(), "the first caller was cancelled");
        assert!(
            cache.inflight.lock().unwrap().is_empty(),
            "a cancelled sole caller leaves no flight behind"
        );
        let got = cache
            .lookup(
                "acme/x",
                now,
                || async {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(answer("acme/x", "resolved", &[T1]))
                },
                repo_tenants_cacheable,
            )
            .await;
        assert_eq!(got, Ok(answer("acme/x", "resolved", &[T1])));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the later lookup re-fetched"
        );
        assert!(cache.inflight.lock().unwrap().is_empty());
    }

    /// A leader finishes with a failure while a joined waiter has not yet
    /// been polled again. The finished flight must leave the in-flight map
    /// anyway (the `initialized()` half of the guard's check), so a newcomer
    /// that misses the cache RE-FETCHES rather than being handed the old
    /// failure. Without that half the waiter's handle keeps the cell alive
    /// and the newcomer joins it.
    #[tokio::test]
    async fn a_finished_flight_is_removed_even_while_a_waiter_still_holds_it() {
        use futures::FutureExt;
        let cache: KeyCache<String, RepoTenantsResult> = KeyCache::new(Duration::from_secs(60));
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let release = tokio::sync::Notify::new();
        let now = Instant::now();
        let mut leader = Box::pin(cache.lookup(
            "acme/x",
            now,
            || async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                release.notified().await;
                Err(RepoTenantsError::transient("503"))
            },
            repo_tenants_cacheable,
        ));
        assert!((&mut leader).now_or_never().is_none(), "leader is fetching");
        let mut waiter = Box::pin(cache.lookup(
            "acme/x",
            now,
            || async { unreachable!("the waiter joins the leader's flight") },
            repo_tenants_cacheable,
        ));
        assert!(
            (&mut waiter).now_or_never().is_none(),
            "waiter joined the flight"
        );
        release.notify_one();
        assert!(leader.await.is_err(), "the leader's fetch failed");
        // The waiter is still parked holding its handle on the finished cell.
        assert!(
            cache.inflight.lock().unwrap().is_empty(),
            "a finished flight leaves the map even while a waiter holds it"
        );
        let newcomer = cache
            .lookup(
                "acme/x",
                now,
                || async {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(answer("acme/x", "none", &[]))
                },
                repo_tenants_cacheable,
            )
            .await;
        assert!(
            newcomer.is_ok(),
            "the newcomer was not handed the old failure"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        // The parked waiter still gets the result of the flight it joined.
        assert!(waiter.await.is_err());
    }

    /// A finished flight whose result was NOT cacheable (a failure) is gone
    /// once its caller returns, so a later caller asks coord again rather
    /// than being handed the old failure.
    #[tokio::test]
    async fn a_finished_failed_flight_is_not_replayed() {
        let cache: KeyCache<String, RepoTenantsResult> = KeyCache::new(Duration::from_secs(60));
        let now = Instant::now();
        let first = cache
            .lookup(
                "acme/x",
                now,
                || async { Err(RepoTenantsError::transient("503")) },
                repo_tenants_cacheable,
            )
            .await;
        assert!(first.is_err());
        assert!(cache.inflight.lock().unwrap().is_empty());
        let second = cache
            .lookup(
                "acme/x",
                now + Duration::from_secs(1),
                || async { Ok(answer("acme/x", "none", &[])) },
                repo_tenants_cacheable,
            )
            .await;
        assert!(second.is_ok(), "the old failure was not replayed");
    }

    #[test]
    fn display_remote_keeps_path_ats_and_drops_query_strings() {
        assert_eq!(
            display_remote("git@example.org:org/x@v2.git"),
            "example.org:org/x@v2.git"
        );
        assert_eq!(
            display_remote("example.org:org/x@v2.git"),
            "example.org:org/x@v2.git"
        );
        assert_eq!(
            display_remote("C:\\Users\\me@corp\\repo"),
            "C:\\Users\\me@corp\\repo"
        );
        assert_eq!(display_remote("D:/work/me@x/repo"), "D:/work/me@x/repo");
        assert_eq!(
            display_remote("\\\\server\\share\\me@x"),
            "\\\\server\\share\\me@x"
        );
        // A backslash elsewhere is NOT a free pass: both of these used to leak.
        let https_bs = display_remote("https://u:p@host.example/a\\b");
        assert!(!https_bs.contains("u:p"), "{https_bs}");
        let scp_bs = display_remote("user:tok@host.example:org\\repo");
        assert!(!scp_bs.contains("tok"), "{scp_bs}");
        assert_eq!(scp_bs, "host.example:org\\repo");
        let https = display_remote("https://u:p@gitlab.com/a/b.git?private_token=s3cret#frag");
        assert!(
            !https.contains("s3cret") && !https.contains("u:p"),
            "{https}"
        );
        assert!(https.ends_with("gitlab.com/a/b.git"), "{https}");
    }

    #[tokio::test]
    async fn a_directory_outside_any_checkout_is_no_repo() {
        let d = tempfile::tempdir().unwrap();
        let t = cwd_tenant_with(d.path(), Duration::from_secs(5), |_| async {
            Err(RepoTenantsError::transient("must not be asked"))
        })
        .await;
        assert_eq!(t, CwdTenant::NoRepo);
    }

    /// The wire spelling the frontend and the persisted nonce store read.
    #[test]
    fn cwd_tenant_round_trips_with_a_state_tag() {
        let t = CwdTenant::Several {
            repo: "a/b".into(),
            tenant_ids: vec![Uuid::parse_str(T1).unwrap()],
        };
        let v = serde_json::to_value(&t).unwrap();
        assert_eq!(v["state"], "several");
        assert_eq!(v["tenantIds"][0], T1);
        assert_eq!(serde_json::from_value::<CwdTenant>(v).unwrap(), t);
        assert_eq!(
            serde_json::to_value(CwdTenant::NoRepo).unwrap(),
            serde_json::json!({ "state": "no_repo" })
        );
    }
}
