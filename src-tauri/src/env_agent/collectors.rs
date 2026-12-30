//! Best-effort, fail-open, SECRET-FREE collectors for the env-capture agent.
//!
//! Each collector returns a [`Section`] — a `serde_json::Map` whose values are
//! ALWAYS `Value::String`. The envelope contract (see `mod.rs`) requires every
//! section value to be a string.
//!
//! ## Secret-safety invariant (load-bearing)
//!
//! NONE of these collectors may emit a secret VALUE. We capture only NAMES and
//! TOPOLOGY:
//! - `services`: URLs are parsed with the `url` crate and userinfo is STRIPPED
//!   (`set_username("")` + `set_password(None)`) so a DSN like
//!   `postgres://u:pw@h:5432/db` never leaks `pw`. We emit only scheme/host/port.
//! - `db_schema`: schema/table NAMES + counts + version strings — no row data.
//! - `versions`: package/tool version strings parsed from manifests — no secrets.
//! - `env_contract`: env var NAMES only (allowlisted by prefix), value `"present"`.
//!   The VALUE is structurally dropped — we never read `std::env::var(name)`.
//! - `claude_accounts`: account NAMES + selection mode + credential/shortcut
//!   PRESENCE flags. The credential file (`.credentials.json`) is checked for
//!   EXISTENCE only — it is NEVER opened, so an OAuth token can't leak.
//!
//! The `secret_safety_*` unit tests below pin this invariant.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value};
use tracing::warn;

/// A captured section. Every value is a `Value::String` per the envelope
/// contract.
pub type Section = Map<String, Value>;

/// Helper: insert a string-valued key into a section.
fn put(section: &mut Section, key: &str, value: impl Into<String>) {
    section.insert(key.to_string(), Value::String(value.into()));
}

/// Strip userinfo (username + password) from a URL string and return a
/// secret-free `scheme://host[:port]` rendering. Returns `None` when the input
/// doesn't parse as a URL with a host. NEVER includes path/query/userinfo.
///
/// This is the single choke point that guarantees a DSN password can't leak
/// into the `services` section — and, since P2b slice 2, the same choke point
/// the local apply redacts through ([`super::apply_services`]). One
/// implementation, so the capture and the apply can never disagree about what
/// counts as secret-free.
pub(crate) fn sanitize_url(raw: &str) -> Option<String> {
    let mut parsed = url::Url::parse(raw).ok()?;
    // Structurally remove credentials. `set_username`/`set_password` return
    // Err only for cannot-be-a-base URLs (which have no host anyway, filtered
    // below); ignore the result.
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    let host = parsed.host_str()?.to_string();
    let scheme = parsed.scheme().to_string();
    match parsed.port() {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

/// Sanitize a PostgreSQL connection string that may be in EITHER supported
/// form: a `postgres://` URL, or libpq's `key=value` DSN
/// (`host=... port=... user=... password=... dbname=...`).
///
/// # Why this is not just [`sanitize_url`]
///
/// It was, and that silently cost the `services` section its single most
/// important key. `url::Url::parse` rejects a `key=value` DSN outright, so
/// `sanitize_url` returned `None`, and the caller's `if let Some(_)` simply
/// skipped `database_url` — no warning, no marker, nothing. The section then
/// looked *in sync* on a box whose database topology had never been captured at
/// all. That is exactly how the operator box came to sit on a retired database
/// while its drift report showed no database difference to reconcile.
///
/// `tokio_postgres::Config` parses both forms and is already the parser this
/// crate uses for exactly this string (`database/pg/mod.rs`,
/// `env_agent::publish_pg_pool_from_url`), so this reuses it rather than
/// hand-rolling a DSN scanner.
///
/// Secret-free by the same contract as [`sanitize_url`]: only host and port are
/// read off the parsed config — `user`, `password` and `dbname` are never
/// touched — and the result is rendered in the canonical `postgres://host:port`
/// shape so the two input forms converge on ONE comparable value. Without that
/// normalization two boxes spelling the same server differently would read as
/// permanent drift.
pub(crate) fn sanitize_database_url(raw: &str) -> Option<String> {
    // URL form first: it is the canonical spelling, and keeping it on the
    // shared choke point means capture and apply cannot disagree about it.
    if let Some(sanitized) = sanitize_url(raw) {
        return Some(sanitized);
    }

    // libpq `key=value` form.
    let config: tokio_postgres::Config = raw.parse().ok()?;
    let host = match config.get_hosts().first()? {
        tokio_postgres::config::Host::Tcp(h) => h.clone(),
        // `Host::Unix` is a `#[cfg(unix)]` variant, so this arm is unreachable
        // on Windows — which is exactly why it cannot be the only socket check.
        #[allow(unreachable_patterns)]
        _ => return None,
    };
    // libpq reads a host beginning with `/` as a socket DIRECTORY rather than a
    // network host, and on Windows that spelling parses into `Host::Tcp`
    // carrying a filesystem path — so without this the section would publish
    // `postgres:///var/run/postgresql:5432` as if it were a comparable server.
    // A socket path has no cross-box host:port topology and is operator-local,
    // so report nothing rather than something misleading.
    if host.starts_with('/') || host.starts_with('\\') {
        return None;
    }
    // `get_ports()` is empty when the DSN omits `port`; libpq's default is 5432
    // and being explicit keeps two boxes that differ only in explicitness from
    // reading as drift.
    let port = config.get_ports().first().copied().unwrap_or(5432);
    Some(format!("postgres://{host}:{port}"))
}

/// A git remote, normalized to one canonical secret-free
/// `https://<host>/<owner>/<name>` rendering. Returns `None` when the input
/// does not name a host and a two-or-more segment path.
///
/// # Why this is not [`sanitize_url`]
///
/// [`sanitize_url`] returns `scheme://host[:port]` and **discards the path** —
/// which is the whole point for a DSN (the path is the database name, and the
/// comparable fact is the server) and exactly wrong here: a repository's
/// identity IS its path. Reusing it would collapse every GitHub remote on a box
/// to the single value `https://github.com`.
///
/// # Why normalization is load-bearing rather than cosmetic
///
/// `git@github.com:qontinui/qontinui-runner.git`,
/// `https://github.com/qontinui/qontinui-runner.git` and
/// `https://github.com/qontinui/qontinui-runner` are the same repository. Emit
/// them verbatim and two boxes that merely *cloned differently* read as
/// permanent drift that no apply can ever clear — the same failure mode
/// [`sanitize_database_url`] was written to avoid, where two spellings of one
/// server had to converge on ONE comparable value.
///
/// Secret-free by the same contract as its two siblings: userinfo is dropped
/// structurally, so a token-bearing remote
/// (`https://x-access-token:<pat>@github.com/owner/name`) cannot reach the
/// envelope. Only scheme-less SCP-style and `ssh://`/`git://`/`http(s)://`
/// remotes are recognised; anything else returns `None` for the caller to WARN
/// about rather than silently drop.
pub(crate) fn sanitize_git_remote(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // SCP-style (`[user@]host:owner/name`) is not a URL and `url::Url` rejects
    // it, so rewrite it into one first. Detected by "has a colon that is not
    // followed by `//`" — `git@github.com:qontinui/x` vs `ssh://git@…`.
    let as_url = match trimmed.find("://") {
        Some(_) => trimmed.to_string(),
        None => {
            let (host_part, path) = trimmed.split_once(':')?;
            // Strip `user@`; the userinfo is dropped for the same reason
            // `sanitize_url` drops it, and `git@` carries no information anyway.
            let host = host_part.rsplit('@').next()?;
            if host.is_empty() || path.is_empty() {
                return None;
            }
            format!("ssh://{host}/{}", path.trim_start_matches('/'))
        }
    };

    let mut parsed = url::Url::parse(&as_url).ok()?;
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    let host = parsed.host_str()?.to_string();

    // Keep every path segment, so a self-hosted forge that nests groups
    // (`https://git.example.com/team/sub/name`) is not silently truncated to
    // its last two. Drop the `.git` suffix — the single most common spelling
    // difference between two clones of one repository.
    let segments: Vec<&str> = parsed
        .path()
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if segments.len() < 2 {
        return None;
    }
    let mut path = segments.join("/");
    if let Some(stripped) = path.strip_suffix(".git") {
        path = stripped.to_string();
    }
    if path.is_empty() {
        return None;
    }

    // Rendered as `https://` regardless of the input scheme: the scheme is a
    // property of how THIS box chose to clone, not of the repository, so
    // preserving it would reintroduce the drift this function exists to remove.
    // The port is preserved when the remote states one, since a forge on a
    // non-default port is a genuinely different host:port.
    match parsed.port() {
        Some(port) => Some(format!("https://{host}:{port}/{path}")),
        None => Some(format!("https://{host}/{path}")),
    }
}

/// The `repo_<owner>_<name>` key for a canonical remote, with every character
/// outside `[A-Za-z0-9._-]` folded to `_` so the key is a stable, flat envelope
/// key rather than a URL.
///
/// Built from the LAST TWO path segments, which is the owner/name pair on every
/// forge this project uses; a deeper self-hosted path still yields a stable key
/// because the full canonical URL remains the key's VALUE.
fn repo_key(canonical_url: &str) -> Option<String> {
    let path = canonical_url.split_once("://")?.1.split_once('/')?.1;
    let mut segments = path.rsplit('/');
    let name = segments.next()?;
    let owner = segments.next()?;
    if name.is_empty() || owner.is_empty() {
        return None;
    }
    let safe = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    Some(format!("repo_{}_{}", safe(owner), safe(name)))
}

/// Probe whether `127.0.0.1:port` accepts a TCP connection within 200ms.
/// Returns `"listening"` or `"closed"`. Purely a topology signal — no data is
/// exchanged.
fn probe_local_port(port: u16) -> &'static str {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    match std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
        Ok(_) => "listening",
        Err(_) => "closed",
    }
}

/// Known dev-topology service ports (per CLAUDE.md "Service Architecture &
/// Ports"). Each entry is `(logical_name, port)`. The collector probes each and
/// records `"<name>"` → `"listening"|"closed"`.
const KNOWN_DEV_PORTS: &[(&str, u16)] = &[
    ("backend", 8000),
    ("frontend", 3001),
    ("runner_vite", 1420),
    ("runner_mcp", 9876),
    ("supervisor", 9875),
    ("postgres", 5432),
    ("postgres_alt", 5433),
    ("redis", 6379),
    ("minio_api", 9000),
    ("minio_console", 9001),
];

/// Collect the `services` section: secret-free topology derived from the active
/// profile (`profiles::load`) plus liveness probes of the known dev ports.
///
/// Returns `None` only if NOTHING could be collected (never happens in practice
/// — the port probes always yield at least the known-port set), so the
/// isolation driver in `mod.rs` keeps the section.
pub async fn collect_services() -> Option<Section> {
    let mut section = Section::new();

    // Topology from the active profile — URLs sanitized (userinfo stripped).
    //
    // `database_url` is captured only when the EXTERNAL arm is configured. A
    // box on the bundled cluster has no comparable value here: that cluster
    // lives on an ephemeral loopback port, which is machine-local by
    // construction, so publishing it would manufacture permanent drift no
    // apply could ever clear. `None` is therefore the correct capture for an
    // embedded-arm box — and, unlike a fabricated value, it is also true.
    let profile = crate::profiles::load();
    if let Some(db) = profile.database_url.as_deref() {
        if let Some(sanitized) = sanitize_database_url(db) {
            put(&mut section, "database_url", sanitized);
        }
    }
    if let Some(redis) = profile.redis_url.as_deref() {
        if let Some(sanitized) = sanitize_url(redis) {
            put(&mut section, "redis_url", sanitized);
        }
    }
    if let Some(coord) = profile.coord_url.as_deref() {
        if let Some(sanitized) = sanitize_url(coord) {
            put(&mut section, "coord_url", sanitized);
        }
    }
    if let Some(blob) = profile.blob.as_ref() {
        // `kind` is a non-secret topology label (minio / s3). The endpoint is a
        // URL — sanitize it. Access/secret keys are NEVER emitted.
        put(&mut section, "blob_kind", blob.kind.clone());
        if let Some(endpoint) = blob.endpoint.as_deref() {
            if let Some(sanitized) = sanitize_url(endpoint) {
                put(&mut section, "blob_endpoint", sanitized);
            }
        }
        if let Some(bucket) = blob.bucket.as_deref() {
            put(&mut section, "blob_bucket", bucket.to_string());
        }
    }

    // Liveness probes of the known dev ports. Each probe is bounded at 200ms.
    for (name, port) in KNOWN_DEV_PORTS {
        let key = format!("port_{name}_{port}");
        put(&mut section, &key, probe_local_port(*port));
    }

    if section.is_empty() {
        None
    } else {
        Some(section)
    }
}

/// Collect the `db_schema` section from the live PG pool published by the
/// binary at boot (`super::publish_pg_pool`). Each query is `.ok()`-guarded so
/// a partial PG (e.g. no `alembic_version` table) still yields what it can.
///
/// THIS is the high-value collector — it catches stale-schema drift (a machine
/// running an old alembic head, or missing tables). Returns `None` if PG is
/// unreachable so the section is omitted entirely.
pub async fn collect_db_schema() -> Option<Section> {
    let pool = super::pg_pool()?;
    let client = pool.get().await.ok()?;

    let mut section = Section::new();

    // server_version — `SELECT version()`.
    if let Ok(row) = client.query_one("SELECT version()", &[]).await {
        if let Ok(v) = row.try_get::<_, String>(0) {
            put(&mut section, "server_version", v);
        }
    }

    // alembic_head — `SELECT version_num FROM alembic_version`. Table may be
    // absent on a bare PG; guarded.
    if let Ok(row) = client
        .query_one("SELECT version_num FROM alembic_version", &[])
        .await
    {
        if let Ok(v) = row.try_get::<_, String>(0) {
            put(&mut section, "alembic_head", v);
        }
    }

    // Schema list — names only.
    if let Ok(rows) = client
        .query(
            "SELECT schema_name FROM information_schema.schemata ORDER BY schema_name",
            &[],
        )
        .await
    {
        let names: Vec<String> = rows
            .iter()
            .filter_map(|r| r.try_get::<_, String>(0).ok())
            .collect();
        if !names.is_empty() {
            put(&mut section, "schemas", names.join(","));
        }
    }

    // Per-schema table counts — grouped from information_schema.tables. Values
    // are stringified counts. Key form: `tables_<schema>`.
    if let Ok(rows) = client
        .query(
            "SELECT table_schema, count(*)::bigint \
             FROM information_schema.tables \
             WHERE table_type = 'BASE TABLE' \
             GROUP BY table_schema ORDER BY table_schema",
            &[],
        )
        .await
    {
        for r in &rows {
            let schema: String = match r.try_get::<_, String>(0) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let count: i64 = r.try_get::<_, i64>(1).unwrap_or(0);
            put(&mut section, &format!("tables_{schema}"), count.to_string());
        }
    }

    if section.is_empty() {
        None
    } else {
        Some(section)
    }
}

/// Why a configured `scope_root` was NOT used. Every variant means the operator
/// declared a capture scope and the agent measured somewhere else — the one
/// situation where falling back silently would be worse than the stale value,
/// because the resulting drift reading looks legitimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeRootRejection {
    /// The value was empty or all whitespace — indistinguishable from unset.
    Blank,
    /// The value was a RELATIVE path. Rejected because resolving it against the
    /// process's cwd would reintroduce the exact launch-dependence this whole
    /// mechanism exists to remove: the probe would land somewhere different
    /// depending on where the runner was started from.
    Relative,
    /// The path is absolute but is not an existing directory (missing, or a
    /// file). Handing it back as a cwd would make every probe spawn fail and
    /// silently zero the whole `versions` section.
    NotADirectory,
}

impl ScopeRootRejection {
    /// Operator-facing reason, used verbatim in the capture WARN and in
    /// `env show`'s `scope_root_status`.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Blank => "value is empty",
            Self::Relative => {
                "path is relative — a relative scope root resolves against the runner's \
                 launch directory, which is the non-determinism this setting exists to remove"
            }
            Self::NotADirectory => "path is not an existing directory",
        }
    }
}

/// WHICH kind of scope a capture's toolchain probes ran in.
///
/// The PATH is not comparable across boxes — a Windows home directory and a
/// Linux one differ while meaning exactly the same thing — but the KIND is.
/// That is what makes it safe to ship in the envelope and to compare: two
/// boxes both on [`Self::Default`] measured the same concept (their default
/// toolchain), whereas a [`Self::Declared`] box measured one specific tree and
/// is not describing the same quantity at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeScopeKind {
    /// An operator-declared `scope_root` was honoured — the numbers describe
    /// that tree, not the box.
    Declared,
    /// The home directory: the box's DEFAULT toolchain, i.e. what shim-based
    /// managers answer outside any project tree. Also the outcome when a
    /// configured value had to be dropped.
    Default,
    /// No home directory at all, so the probes inherited the runner's cwd.
    /// Not comparable with anything.
    Inherited,
}

impl ProbeScopeKind {
    /// The stable wire string carried in `versions.probe_scope_kind`.
    pub fn wire(self) -> &'static str {
        match self {
            Self::Declared => "declared",
            Self::Default => "default",
            Self::Inherited => "inherited",
        }
    }
}

/// The resolved capture scope plus, when applicable, the configured value that
/// was dropped to reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeScope {
    /// Directory the probes run in. `None` means "spawn without setting a cwd"
    /// (inherit) — only reachable when there is no home directory at all.
    pub root: Option<std::path::PathBuf>,
    /// `Some` iff a `scope_root` was configured but NOT honoured.
    pub rejected: Option<ScopeRootRejection>,
    /// Which KIND of scope this is — the part that is comparable across boxes.
    pub kind: ProbeScopeKind,
}

/// Pure resolution of the declared capture scope from a configured value.
///
/// Resolution order, first hit wins:
/// 1. The configured `scope_root`, when it is non-blank, **absolute**, and an
///    existing directory.
/// 2. The user's home directory — the box's DEFAULT toolchain, i.e. what
///    shim-based managers answer outside any project tree.
/// 3. `None` (inherit). Only when there is no home directory at all.
///
/// An unusable configured value FALLS THROUGH rather than failing the capture:
/// the collectors are fail-open by construction, and a stale config entry must
/// not silently zero the whole `versions` section. It is reported via
/// [`ProbeScope::rejected`] so the fall-through is never invisible.
///
/// **Deliberately NOT the compile-time `CARGO_MANIFEST_DIR`.** That path
/// measures which source tree the binary was BUILT from, not the box — the same
/// confusion that makes `runner_crate_version` and friends repo-derived rather
/// than appliable. Anchoring the probe there would reintroduce that bug on the
/// observed keys, which are the only ones a P2b apply can actually move.
///
/// **Deliberately NOT the inherited cwd.** That is the defect this exists to
/// fix: it makes the captured version a function of how the runner was
/// launched, so the drift oracle cannot be trusted to compare like with like.
/// A relative configured path is rejected for the same reason — it is the
/// inherited cwd wearing a configured value's clothes.
pub fn resolve_probe_scope(configured: Option<&str>) -> ProbeScope {
    let home = || dirs::home_dir().filter(|h| h.is_dir());
    let Some(raw) = configured else {
        let root = home();
        return ProbeScope {
            kind: kind_for(&root),
            root,
            rejected: None,
        };
    };

    let trimmed = raw.trim();
    let rejection = if trimmed.is_empty() {
        Some(ScopeRootRejection::Blank)
    } else {
        let path = std::path::PathBuf::from(trimmed);
        if !path.is_absolute() {
            Some(ScopeRootRejection::Relative)
        } else if !path.is_dir() {
            Some(ScopeRootRejection::NotADirectory)
        } else {
            return ProbeScope {
                root: Some(path),
                rejected: None,
                kind: ProbeScopeKind::Declared,
            };
        }
    };

    // A REJECTED configured value lands on the home directory, so it reports
    // `default` — which is the truth about what was measured. The rejection
    // itself is reported separately (`rejected`, the capture WARN, `env show`);
    // conflating the two here would make the provenance lie about the
    // measurement in order to preserve the operator's intent.
    let root = home();
    ProbeScope {
        kind: kind_for(&root),
        root,
        rejected: rejection,
    }
}

/// Classify a root that came from the FALLBACK chain. An honoured declaration
/// is stamped [`ProbeScopeKind::Declared`] at its own return site and never
/// reaches here.
fn kind_for(root: &Option<std::path::PathBuf>) -> ProbeScopeKind {
    if root.is_some() {
        ProbeScopeKind::Default
    } else {
        ProbeScopeKind::Inherited
    }
}

/// Resolve the declared capture scope from the on-disk config, WARNing when a
/// configured value had to be dropped.
///
/// The warn is the point: a dropped scope root produces a capture that is
/// perfectly well-formed and quietly measured somewhere the operator did not
/// choose, so it cannot be caught by looking at the envelope. See
/// [`resolve_probe_scope`] for the resolution order.
pub fn probe_scope() -> ProbeScope {
    let configured = super::config::EnvAgentConfig::load().and_then(|c| c.scope_root);
    let scope = resolve_probe_scope(configured.as_deref());
    if let Some(rejection) = scope.rejected {
        tracing::warn!(
            "env_agent: ignoring configured scope_root {:?} ({}) — probing in {} instead; \
             fix with `qontinui-runner env scope-root --path <absolute-dir>`",
            configured.as_deref().unwrap_or(""),
            rejection.reason(),
            scope
                .root
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "the inherited working directory".to_string()),
        );
    }
    scope
}

/// The directory the toolchain `--version` probes run in. Thin accessor over
/// [`probe_scope`] for callers that only need the path.
pub fn probe_scope_root() -> Option<std::path::PathBuf> {
    probe_scope().root
}

/// Wall-clock budget for the FIRST `<cmd> --version` probe during CAPTURE.
///
/// Deliberately tight: capture runs on a loop against three tools (interval from
/// `QONTINUI_ENV_CAPTURE_INTERVAL_SECS`, default 900s but **floored at 60s**, so
/// the tick this has to fit inside is operator-configurable and can be one
/// minute — see [`super::capture_interval_secs`]), and a wedged shim must cost
/// the runner seconds, not minutes. The budget itself is NOT the thing to relax
/// — what a box under load needs is for *exceeding* it to be represented
/// honestly (see [`ProbeOutcome::TimedOut`]), not for the runner to sit on a
/// wedged shim for minutes.
///
/// Exceeding it is no longer a verdict on its own: it opens the confirmation
/// ladder in [`version_of_confirmed`], and only a key that survives the whole
/// ladder is reported unmeasured.
const CAPTURE_PROBE_BUDGET: Duration = Duration::from_secs(3);

/// Budget for the SECOND, confirming `<cmd> --version` attempt, made only after
/// the first one timed out and the resolved binary did not prove itself a stub.
///
/// **Composition — this pair, not [`CAPTURE_PROBE_BUDGET`] alone, is what bounds
/// a capture.** A key is probed at most twice and only the timeout arm retries,
/// so the worst case for one key is `CAPTURE_PROBE_BUDGET + this` = 13s, and for
/// the whole `versions` section (three keys, by construction — see
/// [`super::apply_versions::APPLIABLE_TOOLS`]) 39s.
///
/// **Where that 39s actually lands.** At the 900s default interval it is 4% of a
/// tick; at the 60s FLOOR an operator can configure
/// (`QONTINUI_ENV_CAPTURE_INTERVAL_SECS`) it is 65% of one. So the honest claim
/// is bounded-and-known, not negligible: the capture is a `spawn_blocking` task
/// (see `super::build_envelope`) precisely because 39s is long enough to matter,
/// and an operator who shortens the interval towards the floor is choosing to
/// spend most of a tick on probes in the worst case. The prose this replaced
/// said "seconds, not minutes against a 15-minute loop", which was true only of
/// the default and only if nobody ever set the variable.
///
/// Why a longer budget rather than a second one at 3s: the observed failure is a
/// box under load, where `rustc --version` has been measured between 173 ms and
/// 6858 ms at 14% CPU idle. A repeat at the same budget would re-lose the same
/// races; a genuinely-present-but-slow tool answers inside 10s, while a wedged
/// shim does not answer at any budget worth paying on a periodic loop.
const CAPTURE_PROBE_RETRY_BUDGET: Duration = Duration::from_secs(10);

/// After this many CONSECUTIVE captures reporting the same key unmeasured, the
/// per-capture warn escalates from "the box was busy" to "this probe is wedged
/// and will not self-resolve". Four captures spans three intervals — ~45 minutes
/// at the 900s default, ~3 at the 60s floor — long enough at the default that
/// transient load has had every chance to clear. The warn carries the REAL
/// elapsed time rather than a hardcoded one; see [`unknown_streak_message`].
///
/// It deliberately does NOT decay to [`ProbeOutcome::Failed`]: "we still cannot
/// read it" never becomes "you do not have it", because the action that
/// classification unlocks is installing over a toolchain nobody measured — the
/// exact defect this whole path exists to prevent. The escalation is louder, not
/// more permissive.
const UNKNOWN_STREAK_ALARM: u32 = 4;

/// What one bounded `<cmd> --version` probe actually established.
///
/// The two failure arms are NOT interchangeable, and collapsing them into a
/// single `None` is what made a busy box look like a box missing its toolchain:
///
/// - [`Failed`](Self::Failed) — spawn error, non-zero exit, or empty output. The
///   tool is genuinely not usable here, so a canonical key this box lacks really
///   IS missing and really IS something an apply should install.
/// - [`TimedOut`](Self::TimedOut) — the child was still running when the budget
///   expired and was killed. This says nothing whatsoever about the installed
///   version; it says the box was busy. `rustc --version` has been measured on
///   this fleet between 173 ms and 6858 ms at 14% CPU idle, so this arm is a
///   routine outcome, not a pathological one.
///
/// From [`version_of_within`] this is a CANDIDATE verdict, not a finding:
/// [`version_of_confirmed`] must rule out a stub binary and spend a second,
/// longer attempt before it stands. "We do not know" is the answer with the
/// widest blast radius here (it suppresses an apply), so it is the one that has
/// to be earned rather than defaulted into.
///
/// Callers that genuinely do not care (the apply's post-install re-probe, which
/// treats "no answer" as "verification failed" either way) collapse it with
/// [`into_version`](Self::into_version).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    /// The probe finished inside its budget; carries the trimmed first line.
    Measured(String),
    /// The probe was still running at the deadline and was killed. The value is
    /// UNKNOWN — never treat this as "the tool is absent".
    TimedOut,
    /// Spawn failure, non-zero exit, or no output: genuinely not usable here.
    Failed,
}

impl ProbeOutcome {
    /// The measured version, discarding WHY there wasn't one. Only for callers
    /// that treat both failure arms identically.
    pub(crate) fn into_version(self) -> Option<String> {
        match self {
            Self::Measured(v) => Some(v),
            Self::TimedOut | Self::Failed => None,
        }
    }
}

/// Run a bounded `<cmd> --version` and report what it established, taking every
/// cheap step available to keep [`ProbeOutcome::TimedOut`] an ESTABLISHED FACT
/// rather than the residue left when nothing else matched. Mirrors
/// `fleet::detect_claude_code_now`'s bounded subprocess pattern.
///
/// `cwd` is the declared capture scope (see [`probe_scope_root`]). `None`
/// inherits the parent's cwd — reserved for the no-home-directory case, since
/// an inherited cwd is exactly what makes this probe non-deterministic.
fn version_of(cmd: &str, args: &[&str], cwd: Option<&Path>) -> ProbeOutcome {
    version_of_confirmed(
        cmd,
        args,
        cwd,
        CAPTURE_PROBE_BUDGET,
        CAPTURE_PROBE_RETRY_BUDGET,
    )
}

/// The confirmation ladder behind [`version_of`], with explicit budgets so the
/// whole ladder is testable in milliseconds instead of seconds.
///
/// `TimedOut` is the ONLY outcome that says "we do not know", and an outcome
/// that means "we do not know" must be earned, not defaulted into. Three things
/// stand between a slow first probe and that verdict:
///
/// 1. [`version_of_within`] drains both pipes concurrently, so a shim that
///    writes more than a pipe buffer (~4 KB) before exiting — an nvm-windows
///    "no version selected" dump, a corepack/volta banner — exits normally and
///    classifies on its exit status instead of blocking on its own write.
/// 2. Anything that timed out gets ONE more attempt at `retry_budget`. A
///    present-but-slow tool answers there; a wedged one does not.
/// 3. ONLY THEN is the resolved binary inspected: an App Execution Alias
///    placeholder spawns cleanly and hangs forever, which is indistinguishable
///    from a busy box by the clock alone, so proving one is POSITIVE evidence of
///    absence. See [`is_non_executable_stub`].
///
/// **Step 3 runs LAST, and that ordering is the fix for a live regression.** It
/// used to sit between steps 1 and 2, so a tool the stub check misjudged never
/// got its confirming attempt at all — the single mechanism that rescues a
/// slow-but-present tool was spent nowhere on exactly the boxes where the check
/// misfires. `rustc --version` has been measured on this fleet at 6858 ms, well
/// past the 3s first budget, so reaching step 3 is routine rather than
/// pathological and a wrong answer there installs over a live toolchain. Every
/// probe now gets its confirming attempt before ANY negative verdict; a check
/// that needs to pre-empt the retry to be useful is a check that is deciding on
/// too little.
///
/// Only a key that survives all three is reported unmeasured.
fn version_of_confirmed(
    cmd: &str,
    args: &[&str],
    cwd: Option<&Path>,
    budget: Duration,
    retry_budget: Duration,
) -> ProbeOutcome {
    version_of_confirmed_with(
        cmd,
        args,
        cwd,
        budget,
        retry_budget,
        &is_non_executable_stub,
    )
}

/// [`version_of_confirmed`] with an injectable stub check, so the LADDER ORDER
/// is testable without an App Execution Alias — a shape no test can create.
///
/// Injecting a check that condemns everything and still getting `Measured` out
/// of a tool that answers on the retry is the direct pin on step 3 running last.
fn version_of_confirmed_with(
    cmd: &str,
    args: &[&str],
    cwd: Option<&Path>,
    budget: Duration,
    retry_budget: Duration,
    is_stub: &dyn Fn(&Path) -> bool,
) -> ProbeOutcome {
    let first = version_of_within(cmd, args, cwd, budget);
    if first != ProbeOutcome::TimedOut {
        return first;
    }

    let second = version_of_within(cmd, args, cwd, retry_budget);
    if second != ProbeOutcome::TimedOut {
        return second;
    }

    if let Some(path) = resolve_executable(cmd) {
        if is_stub(&path) {
            warn!(
                "env_agent: `{cmd}` resolves to {} — a Windows App Execution Alias placeholder, \
                 which spawns cleanly and then never answers. It answered at neither budget, so \
                 classifying it as ABSENT (a definite negative), not as unmeasured.",
                path.display(),
            );
            return ProbeOutcome::Failed;
        }
    }

    second
}

/// Resolve a command to the file [`std::process::Command::spawn`] would
/// actually execute. Used ONLY to inspect a binary after its probe timed out —
/// a bare `Command::spawn` tells us nothing about WHAT it spawned, and that is
/// exactly what separates "absent tool wearing an alias" from "busy box".
///
/// **It must mirror `spawn`, not PATH folklore.** Inspecting a DIFFERENT file
/// from the one that ran is worse than not inspecting at all: the verdict it
/// feeds ([`is_non_executable_stub`] → `Failed` → installable) is then a
/// statement about a file that never executed. Rust std's Windows `resolve_exe`
/// is the spec here, and it is narrower than PATH+PATHEXT lore in three ways
/// this function used to get wrong:
///
/// - **`.exe` only, and only when the name carries no dot of its own.** std does
///   NOT consult `PATHEXT`, so a `python.cmd` / `.bat` / `.com` on PATH is
///   something `spawn` will refuse to run — returning it meant stubbing-out a
///   file the probe never touched.
/// - **No bare-name candidate on Windows.** An extensionless `python` (a
///   Git-for-Windows `usr/bin` shell script, say) sitting ahead of the real
///   `python.exe` was tried FIRST and returned, though std would never run it.
/// - **The running EXE's own directory is searched BEFORE PATH.** That is where
///   std looks first, so a name shadowed there resolves to the runner's copy.
///
/// Empty `PATH` entries (a `;;` or a trailing `;`) are dropped: `split_paths`
/// yields an empty `PathBuf` for them, and `dir.join(cmd)` would then produce a
/// RELATIVE path resolved against the runner process's cwd — a silent second cwd
/// in a module whose whole scope story is that the probe runs where it was told.
///
/// Uses `symlink_metadata` throughout: a Windows App Execution Alias is a
/// reparse point whose target does not resolve, so `Path::is_file` (which
/// follows) can report `false` for the very file we need to look at.
fn resolve_executable(cmd: &str) -> Option<PathBuf> {
    fn is_existing_file(path: &Path) -> bool {
        std::fs::symlink_metadata(path)
            .map(|m| !m.is_dir())
            .unwrap_or(false)
    }

    let raw = Path::new(cmd);
    // Already a path, not a name to look up.
    if raw.components().count() > 1 {
        return is_existing_file(raw).then(|| raw.to_path_buf());
    }

    // The candidate FILE NAMES, in the order the loader tries them.
    let names: Vec<String> = if cfg!(windows) {
        if cmd.contains('.') {
            vec![cmd.to_string()]
        } else {
            vec![format!("{cmd}.exe")]
        }
    } else {
        vec![cmd.to_string()]
    };

    // The DIRECTORIES, in the order the loader searches them.
    let mut dirs: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        if let Some(own_dir) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
        {
            dirs.push(own_dir);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path_var).filter(|d| !d.as_os_str().is_empty()));
    }

    for dir in dirs {
        for name in &names {
            let candidate = dir.join(name);
            if is_existing_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// `IO_REPARSE_TAG_APPEXECLINK` — a Windows App Execution Alias. THE positive
/// fact this check is built on.
const IO_REPARSE_TAG_APPEXECLINK: u32 = 0x8000_001B;
/// `IO_REPARSE_TAG_SYMLINK` — an ordinary NTFS symbolic link, to be FOLLOWED.
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
/// `IO_REPARSE_TAG_MOUNT_POINT` — a junction; also a thing to follow.
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;

/// The on-disk shape of one resolved path, as far as the filesystem can tell.
/// Split out from the filesystem so [`stub_verdict`] can be unit-tested over
/// shapes this box may not be able to CREATE (a symlink needs Developer Mode or
/// admin; an App Execution Alias cannot be forged at all).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileShape {
    is_dir: bool,
    len: u64,
    /// The Windows reparse tag, when this file is a reparse point AND the tag
    /// could be read. `None` covers both "an ordinary file" and "we could not
    /// find out" — see [`stub_verdict`] for why those fold together safely.
    reparse_tag: Option<u32>,
    /// True when the OS reports a reparse point, whatever its tag. Lets the
    /// fallback arm fire when the tag read itself failed.
    is_reparse_point: bool,
    /// Whether the path sits under a `WindowsApps` directory. Only ever used to
    /// NARROW the tagless fallback, never to condemn on its own.
    under_windows_apps: bool,
}

/// What [`stub_verdict`] concluded about one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StubVerdict {
    /// Positive evidence the tool is absent: this file cannot be a working
    /// executable.
    Stub,
    /// This file says nothing that would justify a negative verdict.
    NotStub,
    /// A link: it says nothing ITSELF. Follow it and judge the target.
    FollowLink,
}

/// Classify one file's shape. **Pure — unit-tested, including over shapes this
/// box cannot create.**
///
/// **A 0-byte file is NOT evidence of absence, and treating it as such was a
/// live regression.** On NTFS a symlink is a 0-byte reparse point, so
/// `symlink_metadata().len()` reports 0 for ANY symlinked exe — and every rustup
/// proxy is exactly that (`~/.cargo/bin/rustc.exe` → `rustup.exe`, measured 0
/// bytes on this fleet). Condemning 0-byte files therefore condemned a working,
/// current toolchain: the probe would time out under load, the stub check would
/// call it `Failed`, the key would diff as `Missing`, and `env apply` would
/// install over it. That is the exact harm this whole path exists to prevent,
/// re-entered from the other side.
///
/// The 0-byte-ness is also not what makes an App Execution Alias a stub — the
/// same directory holds ~34 WORKING 0-byte aliases on this box (`wsl.exe`,
/// `winget.exe`, `wt.exe`, `bash.exe`). What makes the placeholder a stub is its
/// reparse TAG plus the fact that it answered at neither budget, so that is what
/// is checked, in that order:
///
/// - a symlink or junction is FOLLOWED and its target judged instead;
/// - an `IO_REPARSE_TAG_APPEXECLINK` is a stub;
/// - a reparse point whose tag could not be read, 0 bytes, under `WindowsApps`,
///   is a stub too — the same file seen through a failed tag read, and narrow
///   enough that an ordinary file can never land there;
/// - everything else, 0 bytes or not, is NOT a stub. A plain 0-byte exe cannot
///   be `CreateProcess`d at all, so it fails to SPAWN and is reported `Failed`
///   long before this check is reached.
///
/// Fail-safe direction is NotStub: an unknown shape must fall through to
/// "unmeasured", which suppresses an apply, never to "absent", which triggers
/// one.
///
/// **Residual, stated rather than hidden:** an INSTALLED Store app wears the
/// same `IO_REPARSE_TAG_APPEXECLINK` as an uninstalled one — the difference
/// lives inside the reparse buffer, not in the tag or the file shape. What
/// separates them for us is the CLOCK, and only because this runs last: an
/// installed app's alias launches the app, which answers, so reaching here means
/// the alias produced nothing at 3s AND nothing at 10s. That is the whole of the
/// evidence, and it is why the check may not move earlier in the ladder.
fn stub_verdict(shape: &FileShape) -> StubVerdict {
    if shape.is_dir {
        return StubVerdict::NotStub;
    }
    match shape.reparse_tag {
        Some(IO_REPARSE_TAG_SYMLINK | IO_REPARSE_TAG_MOUNT_POINT) => {
            return StubVerdict::FollowLink
        }
        Some(IO_REPARSE_TAG_APPEXECLINK) => return StubVerdict::Stub,
        _ => {}
    }
    if shape.is_reparse_point
        && shape.reparse_tag.is_none()
        && shape.len == 0
        && shape.under_windows_apps
    {
        return StubVerdict::Stub;
    }
    StubVerdict::NotStub
}

/// Read one path's [`FileShape`]. `None` when the path cannot be stat'd at all.
///
/// `symlink_metadata` on purpose: an App Execution Alias is a reparse point
/// whose target does not resolve, so anything that FOLLOWS reports `false`/error
/// for the very file we need to look at.
fn file_shape(path: &Path) -> Option<FileShape> {
    let md = std::fs::symlink_metadata(path).ok()?;
    let mut shape = FileShape {
        is_dir: md.is_dir(),
        len: md.len(),
        reparse_tag: None,
        is_reparse_point: false,
        under_windows_apps: path
            .components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case("WindowsApps")),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        shape.is_reparse_point = md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        if shape.is_reparse_point {
            // The tag is the whole discriminator, so read it from the OS rather
            // than inferring it. `FileType::is_symlink` is the std fallback: it
            // is true for exactly the two tags std knows how to follow, and
            // false for an App Execution Alias.
            shape.reparse_tag =
                reparse_tag_of(path).or_else(|| md.is_symlink().then_some(IO_REPARSE_TAG_SYMLINK));
        }
    }
    #[cfg(not(windows))]
    {
        shape.is_reparse_point = md.is_symlink();
        if md.is_symlink() {
            shape.reparse_tag = Some(IO_REPARSE_TAG_SYMLINK);
        }
    }
    Some(shape)
}

/// The reparse tag of `path`, via `FindFirstFileW`'s `dwReserved0` — the
/// documented way to read a tag without opening (and thus following) the file.
/// `None` when the path cannot be enumerated or is not a reparse point.
#[cfg(windows)]
fn reparse_tag_of(path: &Path) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let mut data: WIN32_FIND_DATAW = std::mem::zeroed();
        let handle = FindFirstFileW(wide.as_ptr(), &mut data);
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        FindClose(handle);
        (data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0).then_some(data.dwReserved0)
    }
}

/// How many links [`is_non_executable_stub`] will follow before giving up.
/// Bounded so a link cycle costs a handful of `stat`s rather than the capture.
const MAX_LINK_HOPS: usize = 8;

/// True when this file CANNOT be a working executable — positive evidence of an
/// absent tool, cheap enough to check after both probe attempts have failed.
///
/// The motivating case: on a box with no real Python, `python` resolves to
/// `%LOCALAPPDATA%\Microsoft\WindowsApps\python.exe`, an App Execution Alias
/// placeholder that spawns fine and then hangs. By the clock that is
/// indistinguishable from a slow tool, and classifying it unmeasured would leave
/// a box that genuinely needs Python installed permanently un-installable.
///
/// A LINK is followed to its target and the target judged, which is what keeps a
/// rustup proxy (`rustc.exe` → `rustup.exe`, a 0-byte reparse point on NTFS)
/// out of the stub arm. A dangling link resolves to nothing and returns `false`
/// — it cannot spawn either, but it would have failed at spawn time and been
/// reported `Failed` there, so there is nothing for this check to add.
///
/// See [`stub_verdict`] for the classification itself.
fn is_non_executable_stub(path: &Path) -> bool {
    let mut current = path.to_path_buf();
    for _ in 0..MAX_LINK_HOPS {
        let Some(shape) = file_shape(&current) else {
            return false;
        };
        match stub_verdict(&shape) {
            StubVerdict::Stub => return true,
            StubVerdict::NotStub => return false,
            StubVerdict::FollowLink => {
                let Ok(target) = std::fs::read_link(&current) else {
                    return false;
                };
                // A link target may be relative TO THE LINK, not to any cwd —
                // rustup writes exactly that (`rustc.exe` → `rustup.exe`).
                current = if target.is_absolute() {
                    target
                } else {
                    match current.parent() {
                        Some(dir) => dir.join(target),
                        None => return false,
                    }
                };
            }
        }
    }
    // A cycle, or a chain longer than anything real: we established nothing.
    false
}

/// [`version_of`] with an explicit budget.
///
/// The budget is a parameter so the cwd-plumbing TESTS can use a generous one.
/// They assert (rather than skip) that the probe produced output — the right
/// call, since a silently-returning test prints the same `ok` as a real pass —
/// but with the capture budget baked in, that assertion also fires whenever the
/// machine is merely too busy to start a shell inside 3s. Observed on a box
/// running ~20 concurrent cargo builds: two consecutive runs of the same binary
/// failed on *different* tests of the pair, and passed on the run before.
/// A test budget of [`TEST_PROBE_BUDGET`] keeps "the probe is broken" failing
/// while letting "the box is slow" pass, so the assertion still means what it
/// claims to.
fn version_of_within(
    cmd: &str,
    args: &[&str],
    cwd: Option<&Path>,
    budget: Duration,
) -> ProbeOutcome {
    use std::process::Stdio;
    use std::time::Instant;

    let started = Instant::now();
    let mut command = crate::process_helpers::no_window(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    // A spawn failure is a genuine "not usable here" — the shim does not exist,
    // or is not executable. Nothing about it is a measurement problem.
    let Ok(mut child) = command.spawn() else {
        return ProbeOutcome::Failed;
    };

    // Reap the whole TREE, not just the child. `Child::kill` is
    // `TerminateProcess` on ONE process, and a shim (a rustup proxy, a
    // volta/pyenv-win shim, `cmd /c …`) runs the real tool as a GRANDCHILD
    // holding inherited duplicates of both pipe write ends — so killing the
    // child alone orphans a process AND leaves the pipes without an EOF. The
    // guard drops on every return path below.
    let _tree = crate::process_helpers::ChildTreeGuard::attach(&child);

    // Drain BOTH pipes from the moment the child exists, not after it exits.
    //
    // This is load-bearing, not tidiness. Both streams are `piped()`, the pipe
    // buffer is small (~4 KB on Windows), and a child that fills it BLOCKS in
    // `write` until someone reads. Reading only after `try_wait` observes an
    // exit therefore deadlocks against any shim that is chatty before it exits —
    // an nvm-windows "no version selected" dump, a corepack/volta banner — and
    // the deadlock expires as a timeout, i.e. as "we could not measure this
    // box's toolchain" when in truth the tool answered at length. Draining
    // concurrently turns that entire class back into an ordinary exit.
    let stdout_reader = PipeDrain::spawn(child.stdout.take());
    let stderr_reader = PipeDrain::spawn(child.stderr.take());

    let deadline = started + budget;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // Wait for the readers on a BOUNDED clock, and never by joining.
                // A join here has no timeout: if a grandchild outlived the
                // parent (a corepack/volta background update check is the
                // realistic shape) it still holds the write ends, the pipes
                // never EOF, and `collect_versions` hangs FOREVER — bypassing
                // every budget in this module and stalling the capture loop,
                // whose `MissedTickBehavior::Skip` never advances past a task
                // that does not return. The readers publish into a shared
                // buffer instead, so a partial answer is still readable.
                let drained = wait_for_drain(&stdout_reader, &stderr_reader, READER_DRAIN_GRACE);
                let stdout = stdout_reader.snapshot();
                let stderr = stderr_reader.snapshot();
                if !status.success() {
                    return ProbeOutcome::Failed;
                }
                let out = if stdout.trim().is_empty() {
                    stderr
                } else {
                    stdout
                };
                let first = out.lines().next().unwrap_or("").trim().to_string();
                return if !first.is_empty() {
                    ProbeOutcome::Measured(first)
                } else if drained {
                    // Both pipes reached EOF with nothing in them: the tool ran
                    // and said nothing. A definite negative.
                    ProbeOutcome::Failed
                } else {
                    // We gave up on a reader that never reached EOF. The empty
                    // output is OUR gap, not the box's — "we do not know" is the
                    // only honest verdict, and it is the one that suppresses an
                    // apply rather than triggering one.
                    ProbeOutcome::TimedOut
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    // The readers are left running rather than joined or
                    // awaited: we have given up on this child, and the caller
                    // must not wait on it. They own nothing of ours (the buffer
                    // is an `Arc`), and dropping `_tree` on the way out kills
                    // the grandchildren that would otherwise hold the pipes
                    // open, so they see EOF and exit instead of blocking
                    // forever.
                    //
                    // THE distinguished arm: we killed a live child, so we
                    // learned nothing about the installed version. It is a
                    // candidate verdict only — `version_of_confirmed` must
                    // spend the retry and rule out the stub before it stands.
                    return ProbeOutcome::TimedOut;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            // `try_wait` failing is an OS-level problem with the child handle,
            // not a slow tool — the box did answer, badly.
            Err(_) => return ProbeOutcome::Failed,
        }
    }
}

/// How much of each pipe is KEPT. Only the first line is ever used, so anything
/// past this is read-and-discarded: the deadlock a chatty shim causes is broken
/// by DRAINING, not by keeping, and a cap that stopped reading would re-create
/// it for any tool that prints more than the cap.
const PIPE_KEEP_BYTES: usize = 64 * 1024;

/// How long the EXIT path will wait for the readers to reach EOF before
/// reporting on what it already has.
///
/// A child that has exited has closed its own write ends, so this is normally
/// consumed in microseconds. It is only ever spent when something ELSE still
/// holds a duplicate — precisely the case that used to hang forever.
const READER_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// One child pipe, drained on its own thread into a bounded shared buffer.
///
/// Shared rather than returned-on-join for two reasons: the parent must be able
/// to give up on a reader that will never finish, and a reader blocked on a
/// grandchild's copy of the write end has usually ALREADY read the version line
/// — a partial answer here is a measured probe rather than an unknown one.
struct PipeDrain {
    /// The first [`PIPE_KEEP_BYTES`] read so far.
    kept: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    /// Set when the reader has seen EOF (or given up). The parent polls this
    /// instead of joining.
    finished: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl PipeDrain {
    fn spawn<R: std::io::Read + Send + 'static>(pipe: Option<R>) -> Self {
        use std::sync::atomic::Ordering;

        let kept = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let Some(mut p) = pipe else {
            // No pipe is the same as an immediately-empty one.
            finished.store(true, Ordering::Release);
            return Self { kept, finished };
        };
        let (kept_w, finished_w) = (kept.clone(), finished.clone());
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            let mut seen: usize = 0;
            loop {
                match std::io::Read::read(&mut p, &mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if seen < PIPE_KEEP_BYTES {
                            let room = PIPE_KEEP_BYTES - seen;
                            if let Ok(mut buf) = kept_w.lock() {
                                buf.extend_from_slice(&chunk[..n.min(room)]);
                            }
                        }
                        seen = seen.saturating_add(n);
                        // Deliberately keep READING past the cap and throw the
                        // rest away: a child blocked in `write` never exits.
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            finished_w.store(true, Ordering::Release);
        });
        Self { kept, finished }
    }

    fn is_finished(&self) -> bool {
        self.finished.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whatever has been read so far. Lossy on purpose: a shim emitting non-UTF-8
    /// must not be able to turn a successful probe into an empty one.
    fn snapshot(&self) -> String {
        match self.kept.lock() {
            Ok(buf) => String::from_utf8_lossy(&buf).into_owned(),
            // A panicking reader thread cannot be allowed to poison the probe
            // into a false negative either.
            Err(poisoned) => String::from_utf8_lossy(&poisoned.into_inner()).into_owned(),
        }
    }
}

/// Wait until both readers have reached EOF, or `grace` expires. Returns whether
/// they finished — the caller needs that to tell "the tool printed nothing" from
/// "we stopped reading".
fn wait_for_drain(a: &PipeDrain, b: &PipeDrain, grace: Duration) -> bool {
    let deadline = std::time::Instant::now() + grace;
    loop {
        if a.is_finished() && b.is_finished() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Re-run the EXACT probe [`collect_versions`] uses, with an explicit budget.
///
/// The `versions` apply (P2b slice 3) verifies its own work by re-probing after
/// driving a version manager. That verification is only worth anything if it
/// asks the same question the capture asks — same command, same args, same cwd
/// resolution — so it goes through this one function rather than a lookalike.
/// The budget is a parameter because an operator-invoked apply can afford to
/// wait longer than a periodic capture loop can (whose interval is itself
/// configurable — see [`super::capture_interval_secs`]).
///
/// Collapses [`ProbeOutcome`] to an `Option` on purpose: the apply's
/// verification treats "no answer" as "not verified" whichever arm produced it,
/// and it runs on a budget generous enough that the timeout arm carries no extra
/// information there.
pub(crate) fn probe_tool_version(
    cmd: &str,
    cwd: Option<&Path>,
    budget: Duration,
) -> Option<String> {
    version_of_within(cmd, &["--version"], cwd, budget).into_version()
}

/// Pull a `name = "x.y.z"` value out of a `[section]` of a Cargo.toml string.
/// Tiny hand-roll to avoid a toml-parse dependency in the hot path; tolerant of
/// missing keys (returns `None`). Looks only within the requested top-level
/// `[table]`.
fn cargo_toml_value(contents: &str, table: &str, key: &str) -> Option<String> {
    let mut in_table = false;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_table = trimmed == format!("[{table}]");
            continue;
        }
        if in_table {
            if let Some(rest) = trimmed.strip_prefix(key) {
                let rest = rest.trim_start();
                if let Some(after_eq) = rest.strip_prefix('=') {
                    let val = after_eq.trim().trim_matches('"');
                    if !val.is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
        }
    }
    None
}

// ============================================================================
// Workspace-root bridge (lib ↔ binary)
// ============================================================================
//
// [`collect_versions`] reaches into a SIBLING repo checkout (`qontinui-web`)
// for its python key, and into this repo's own checkout for the node keys, so
// it needs the answer to "where do the Qontinui repo checkouts live on this
// box?".
//
// The runner's ONE door to that question is `crate::workspace_paths` (plan
// `2026-08-04-remove-hardcoded-machine-paths-from-product-code`, slice 1) — but
// that module lives in the BINARY crate and `env_agent` lives in the LIB crate,
// so this module cannot call it. Same crate boundary the PG pool already
// crosses; same bridge shape, deliberately (see `super::publish_pg_pool`): the
// binary publishes the one door here at boot.
//
// What is published is the DOOR ITSELF — a function pointer — not the answer it
// gave at boot. `workspace_paths`'s module header records that a process-global
// memo of the root would be **wrong**, not merely unnecessary: `paths.workspace_root`
// is operator-editable and fleet policy forbids restarting the runner to pick up
// a correction, so a cached value would stay frozen for the process lifetime
// while every other consumer self-corrected on its next cycle. Publishing the
// function keeps this collector on exactly the same resolution the rest of the
// crate sees, re-read per capture. It also removes the second failure a value
// bridge had: with a value, a boot on which nothing resolved published NOTHING,
// permanently, so an operator who then set the setting would never see the
// sibling-tree keys appear.
//
// Until published, resolution falls back to the SHARED resolver in
// `qontinui_types::paths` that the one door itself wraps, minus the single rung
// the lib crate provably cannot read (the runner's `paths.workspace_root`
// setting, which lives behind the bin-crate settings facade). That covers the
// standalone `qontinui_profile env capture` CLI, which has no settings store of
// its own — exactly the reason `publish_pg_pool_from_url` exists next door. An
// unresolved root simply omits the repo-tree keys, which is this section's
// stated contract: missing inputs → key absent, never an error.

/// This repo's checkout directory name. Mirrors
/// `workspace_paths::RUNNER_REPO_DIR`; used both for the fallback anchor walk
/// (whose predicate looks for `<candidate>/qontinui-runner/.git`) and for the
/// `node_*` keys' `<root>/qontinui-runner/package.json` anchor.
const RUNNER_REPO_DIR: &str = "qontinui-runner";

/// The sibling checkout the python constraint key is read from.
const WEB_REPO_DIR: &str = "qontinui-web";

/// The bin crate's workspace-root door, published as a FUNCTION so it is
/// re-evaluated on every capture. See the section header for why a published
/// value would be wrong.
///
/// It hands over the **whole** [`WorkspaceRoot`], not just the path, because
/// two sections now read it and they need different parts of the same answer:
/// [`collect_versions`] wants only the path, while [`collect_repos`] must also
/// publish WHICH rung resolved it (`repos_scope_kind`) so a peer can tell
/// whether two boxes' repo readings are comparable at all. Resolving twice
/// would let those two answers disagree — and the drift oracle would then be
/// comparing a reading taken under one root against one taken under another,
/// silently, which is precisely the class of bug `probe_scope_kind` exists to
/// prevent on the `versions` side.
pub type WorkspaceRootFn = fn() -> qontinui_types::paths::WorkspaceRoot;

static WORKSPACE_ROOT_DOOR: std::sync::OnceLock<WorkspaceRootFn> = std::sync::OnceLock::new();

/// Publish the runner's one workspace-root door
/// (`crate::workspace_paths::workspace_root`) so [`collect_versions`] can read
/// the repo checkouts. Called unconditionally by the binary at boot, next to
/// [`super::publish_pg_pool`]. Idempotent — a second call is ignored.
///
/// Takes the door, not its answer: the door re-reads the operator-editable
/// `paths.workspace_root` setting each call, so a correction made while the
/// runner is up is picked up on the next capture rather than at the next
/// restart — which fleet policy forbids anyway. Publishing unconditionally also
/// means a boot on which nothing resolves does not permanently silence the
/// repo-tree keys.
pub fn publish_workspace_root(door: WorkspaceRootFn) {
    let _ = WORKSPACE_ROOT_DOOR.set(door);
}

/// Whether [`workspace_root`] reads the operator's `paths.workspace_root`
/// setting in this process: true once the binary published its door at boot,
/// false in a standalone CLI run (`env capture`, `env apply`) that exits before
/// boot and so resolves without the settings rung. A message naming the
/// "Workspace root" setting is true only when this is.
pub(crate) fn workspace_root_reads_setting() -> bool {
    WORKSPACE_ROOT_DOOR.get().is_some()
}

/// Where the Qontinui repo checkouts live — the published door's answer when
/// the binary supplied one, else the shared resolver's answer with the settings
/// rung unavailable. See the section header for why there are two arms rather
/// than one.
///
/// Returns the full [`WorkspaceRoot`] so a caller can read the resolution's
/// KIND as well as its path; [`collect_versions`] discards the kind with
/// `.into_root()`, [`collect_repos`] publishes it.
fn workspace_root() -> qontinui_types::paths::WorkspaceRoot {
    if let Some(&door) = WORKSPACE_ROOT_DOOR.get() {
        return door();
    }
    // Standalone `qontinui_profile env capture`: no bin crate booted, so no
    // door. This arm provably CANNOT read `paths.workspace_root` (the setting
    // lives behind the bin-crate settings facade), which is why it passes
    // `configured: None` rather than pretending to have looked. It is a
    // process-level capture with no agent session, so `session_repo` is `None`.
    let exe = std::env::current_exe().ok();
    qontinui_types::paths::qontinui_workspace_root(
        None,
        exe.as_deref()
            .map(|e| qontinui_types::paths::WorkspaceAnchor::new(e, RUNNER_REPO_DIR)),
        None,
    )
}

/// The two versions that are properties of THIS BINARY, baked at compile time.
///
/// Both used to be read at RUNTIME out of
/// `env!("CARGO_MANIFEST_DIR")/Cargo.toml` — the manifest of the source tree the
/// binary was BUILT from, on the BUILD host, at a path that need not exist (or,
/// worse, may exist with *different* contents) on the box actually running the
/// binary. That is the hardcoded machine path wearing a macro's clothes, exactly
/// as this module's own `resolve_probe_scope` doc already says; it was invisible
/// to any grep for a `D:` literal. Plan
/// `2026-08-04-remove-hardcoded-machine-paths-from-product-code`, slice 5
/// Phase 8.
///
/// - `runner_crate_version` ← `CARGO_PKG_VERSION`. A genuinely correct bake: it
///   is a property of the binary, not of the box.
/// - `tauri` ← [`tauri::VERSION`], the version of the tauri crate this binary is
///   actually LINKED against. Strictly better than the old value, which was the
///   *declared range* (`"2.5"`) parsed out of the build host's manifest — a
///   constraint, not a fact about the running binary.
///
/// Neither key can go absent, so both are `put` unconditionally.
fn put_binary_versions(section: &mut Section) {
    put(section, "runner_crate_version", env!("CARGO_PKG_VERSION"));
    put(section, "tauri", tauri::VERSION);
}

/// The keys read out of repo checkouts under `workspace_root`: the `node_*` set
/// from this repo's own `package.json` ([`workspace_package_json`]) and
/// `python_constraint` from the sibling `qontinui-web` backend
/// ([`web_backend_pyproject`]).
///
/// The walk origin used to be `env!("CARGO_MANIFEST_DIR")` — see
/// [`put_binary_versions`] for why that was wrong. It now comes from the
/// workspace-root resolution, injected here so the lookup rules are testable
/// against a synthetic tree with no environment read (plan
/// `2026-08-04-remove-hardcoded-machine-paths-from-product-code`, slice 5
/// Phase 8).
fn put_sibling_tree_versions(section: &mut Section, workspace_root: &Path) {
    if let Some(pkg) = workspace_package_json(workspace_root) {
        if let Ok(contents) = std::fs::read_to_string(&pkg) {
            if let Ok(json) = serde_json::from_str::<Value>(&contents) {
                if let Some(name) = json.get("name").and_then(|v| v.as_str()) {
                    put(section, "node_package_name", name.to_string());
                }
                if let Some(ver) = json.get("version").and_then(|v| v.as_str()) {
                    put(section, "node_package_version", ver.to_string());
                }
                // A couple of high-signal deps if present (names + declared
                // ranges — these are public version constraints, not secrets).
                for dep in ["next", "react", "typescript"] {
                    if let Some(range) = json
                        .get("dependencies")
                        .and_then(|d| d.get(dep))
                        .or_else(|| json.get("devDependencies").and_then(|d| d.get(dep)))
                        .and_then(|v| v.as_str())
                    {
                        put(section, &format!("node_dep_{dep}"), range.to_string());
                    }
                }
            }
        }
    }

    if let Some(pyproject) = web_backend_pyproject(workspace_root) {
        if let Ok(contents) = std::fs::read_to_string(&pyproject) {
            // `[tool.poetry.dependencies]` carries `python = "^3.12"`.
            if let Some(py) = cargo_toml_value(&contents, "tool.poetry.dependencies", "python") {
                put(section, "python_constraint", py);
            }
        }
    }
}

// ============================================================================
// python dependency capture — TWO halves, and they are not interchangeable
// ============================================================================
//
// Plan `2026-08-08-ci-tool-registry-and-canonical-configuration-parity`, P3.
//
// ## The gap
//
// The captured `versions` vocabulary carried a `node_dep_` prefix (per-dep keys
// built as `format!("node_dep_{dep}")`, see [`put_sibling_tree_versions`]) and
// **no python equivalent** — `git grep python_dep_ origin/main` was empty in
// both qontinui-runner and qontinui-web. `python_constraint` was never a
// substitute: it is the single INTERPRETER constraint (`^3.12`) out of
// `tool.poetry.dependencies.python`, so the largest python surface in the fleet
// contributed nothing a drift oracle could compare.
//
// ## Why one half would have re-created the bug it fixes
//
// The obvious fix — mirror `node_dep_` for python — closes the *vocabulary*
// gap and NOT the drift gap, because of two facts that only bite together:
//
// 1. `node_dep_*` stores the **declared range** out of `package.json`, not an
//    installed version (`collectors.rs`, [`put_sibling_tree_versions`]). So does
//    `python_constraint`. Both are COMMITTED artifacts — as is a lockfile.
//    Two boxes on the same commit hold identical values no matter what is
//    actually installed in their environments.
// 2. Keys the server classifies as repo-**derived** are excluded from the
//    `in_sync` oracle (qontinui-web `devenv_drift.py`): a difference on a
//    derived key yields severity `info` and leaves `in_sync == True`.
//
// Compose them and a python capture built only from pyproject/poetry.lock,
// classified derived, reports `in_sync: True` for a box whose site-packages
// differ completely — the exact "reports success while measuring nothing" class
// this phase exists to remove, rebuilt by the fix for it.
//
// So this module ships BOTH halves, with deliberately DIFFERENT prefixes
// because the prefix is what selects the server-side classification:
//
// | half | prefix | reads | classification | answers |
// |------|--------|-------|----------------|---------|
// | A | `python_dep_` | the backend `pyproject.toml` | repo-derived (`info`) | "what does the project DECLARE" |
// | B | `python_installed_` | a live `pip list` | NOT derived (real drift) | "what is actually INSTALLED here" |
//
// Half A is vocabulary parity with `node_dep_*`: same source kind (a declared
// range), same severity, converging by updating the checkout. qontinui-web has
// already registered `python_dep_` in
// `devenv_section_policy._DERIVED_KEY_PREFIXES` (branch
// `p3/python-dep-drift-policy`), and that registration is why Half A must NOT
// carry installed-version semantics: the server would classify a real
// installed-package difference `info` and hide it.
//
// Half B is what closes the gap. It must NEVER be registered as derived, and
// its prefix is deliberately distinct so it cannot be swallowed by a
// `startswith("python_dep_")` rule.
//
// ## Cardinality — one key per DECLARED dep, a fixed FIVE for the environment
//
// Half A is bounded by the manifest: 37 direct runtime deps declared beside
// `python` in the backend pyproject as measured 2026-08-18. That is the same
// order as `node_dep_*` and the same thing a human edits, so per-key is worth
// its cost — the value of these keys is that a reader sees WHICH declaration
// moved.
//
// Half B is bounded by construction at FIVE keys regardless of environment
// size, because the environment is where the counts explode: the backend's own
// lock already resolves to 133 packages and a real site-packages is larger
// still, so one key per installed package would be hundreds of keys per machine
// per capture — the cost the plan warns about, on the half that runs on every
// box rather than only on boxes with a checkout. A sha256 over the sorted
// `name==version` set buys full-fidelity detection (any package, any version,
// added or removed, moves it) for O(1) keys. What a digest cannot do is say
// WHICH package moved; that is an accepted trade, and it is why Half A exists
// beside it — between them a reader gets "the declaration moved" per-key and
// "something in the environment moved" at a glance.
//
// ## Provenance, and why each half carries its own
//
// [`ProbeScopeKind`] is the precedent: a key that exists so a consumer can tell
// whether canonical's numbers are even COMPARABLE with its own before acting on
// a difference. Both halves follow it.
//
// Half B needs its own scope key rather than leaning on `probe_scope_kind`,
// even though it runs in the same resolved scope. `probe_scope_kind` is
// server-classified **derived**, so a scope difference between two boxes is
// `info` and does not break `in_sync` — exactly the swallowing this half exists
// to avoid. A digest difference caused by measuring two different scopes would
// then be reported as installed drift with nothing to say it was not
// comparable. [`PYTHON_INSTALLED_SCOPE_KEY`] is the non-derived twin.
//
// Half B carries TWO further comparability keys,
// [`PYTHON_INSTALLED_ENV_KIND_KEY`] and [`PYTHON_INSTALLED_INTERPRETER_KEY`],
// because the scope kind does not identify the interpreter. The interpreter
// comes off the inherited PATH, so a runner launched from an activated venv and
// the same runner launched from a plain shell inventory different environments
// on one box — the launch-dependence `resolve_probe_scope` exists to keep out
// of the toolchain keys, landing here on the one family that drives `in_sync`.
// The env kind is the gate that makes those two readings refusable instead of
// silently comparable, and it is sourced from the interpreter itself so it
// cannot disagree with the digest it certifies. Full reasoning, and what the
// gate does NOT fix, in the Half B section header.
//
// ## Silence is never success
//
// Both provenance keys are written UNCONDITIONALLY, including on every rung
// where nothing was found, so "measured, found nothing" is a different wire
// state from "could not measure":
//
// - measured-empty → `python_installed_probe = "measured"`, `..._count = "0"`,
//   a digest present (the digest of the empty set).
// - unmeasurable → `python_installed_probe` names WHY and the count, digest and
//   interpreter keys are ABSENT, so an unmeasured box can never be read as `0`
//   packages.
//
// The COMPLETE `python_installed_probe` vocabulary is exactly these six, and
// [`PythonInventoryProbe::wire`] is its only producer:
//
// | value | meaning |
// |-------|---------|
// | `measured` | the inventory was read; count + digest + interpreter present |
// | `scope_unusable` | the resolved probe scope is not a usable directory |
// | `python_absent` | no `python` on PATH in that scope |
// | `probe_failed` | the interpreter ran and exited non-zero |
// | `probe_timeout` | the probe outlived its budget and was killed |
// | `unparseable_output` | exited 0, output was not the document we can read |
//
// A consumer implementing "anything other than `measured` is not clean" should
// match on `measured` and treat every other value — including one added later —
// as not-clean, rather than enumerating the failures.
//
// **Known residuals, stated rather than hidden.** A capture reports; it cannot
// force a verdict. Two of them are open:
//
// 1. Two boxes BOTH unmeasurable for the same reason hold equal values and
//    would compare clean. Closing that needs the consuming oracle to treat a
//    `python_installed_probe` other than `measured` as not-clean — a
//    qontinui-web change, not a runner one.
// 2. The comparability gate NARROWS the incomparability; it does not close it.
//    Three known blind spots, in rough order of how often they will bite:
//
//    a. `not_venv` means only `sys.prefix == sys.base_prefix`. Conda
//       environments satisfy that (`base` and named envs alike), as do
//       pyenv-managed installs and any second system python. Adding
//       `python_installed_interpreter` catches the largest slice — 3.12 against
//       3.13 no longer passes — but two boxes on different conda envs of the
//       SAME minor version still compare.
//    b. The gate certifies the interpreter's PREFIX, not its `sys.path`.
//       `importlib.metadata.distributions()` walks all of `sys.path`, which
//       `PYTHONPATH` and `.pth` files extend — and `PYTHONPATH` is inherited
//       from the launching shell, i.e. the very launch-dependence this gate was
//       added to expose. Same box, same interpreter, two shells: different
//       inventory, identical `env_kind` and `interpreter`.
//    c. Two boxes that both resolve *a* venv both report `venv`, though the
//       venvs differ.
//
//    None of these makes the published markers WRONG; each is a case where
//    "these digests may be compared" is claimed more confidently than the
//    evidence supports. Closing them needs a declared interpreter resolved the
//    way `scope_root` is — deliberately out of scope here — and, for (b), a
//    `sys.path` fingerprint that would itself have to be path-free to be
//    publishable.

/// Provenance key for Half A: which source the `python_dep_*` declarations came
/// from, including every way there could be none.
///
/// ## Why the `__` infix, and why the prefix is still `python_dep_`
///
/// The prefix must stay `python_dep_` because qontinui-web classifies by
/// `str.startswith`: one prefix registration then covers this meta key too, and
/// a provenance marker can never be split off into "actionable drift" offering
/// to apply a source name.
///
/// Collision with a real package is structurally impossible rather than
/// unlikely: package-derived keys are built from a PEP 503 normalized name
/// ([`normalize_python_dep_name`]), which collapses every run of `-`, `_` and
/// `.` into a SINGLE separator, so no package name can produce a `__` infix.
const PYTHON_DEP_SOURCE_KEY: &str = "python_dep__source";

/// Half B provenance: HOW the installed inventory was obtained, and — when it
/// was not — why. See "Silence is never success" above.
const PYTHON_INSTALLED_PROBE_KEY: &str = "python_installed_probe";

/// Half B scope: WHICH kind of scope the inventory probe ran in. The
/// non-derived twin of `probe_scope_kind`; see the section header for why
/// leaning on that one would let an incomparability difference be swallowed.
const PYTHON_INSTALLED_SCOPE_KEY: &str = "python_installed_scope_kind";

/// Half B COMPARABILITY GATE: which kind of python environment the inventory
/// came from (`venv` | `system` | `unknown`).
///
/// This is not decoration beside the digest — it states whether two digests may
/// be compared AT ALL, the same job `probe_scope_kind` does for the toolchain
/// versions. A consumer that compares digests across differing values here is
/// reading incomparable numbers. Sourced from the interpreter itself
/// (`sys.prefix != sys.base_prefix`), never from `VIRTUAL_ENV`; see the Half B
/// section header for why a shell-set variable could disagree with the very
/// interpreter it would be certifying.
///
/// No path is emitted, only the kind — machine-local strings are dropped
/// structurally throughout this module.
const PYTHON_INSTALLED_ENV_KIND_KEY: &str = "python_installed_env_kind";

/// Half B: the interpreter's own `MAJOR.MINOR`, read in the SAME invocation
/// that produced the inventory.
///
/// The second half of the comparability gate, and the one that carries most of
/// its weight. [`PYTHON_INSTALLED_ENV_KIND_KEY`] only separates venv from
/// not-venv; two boxes on different conda envs, different pyenv installs, or
/// 3.12 against 3.13 all report `not_venv` and would otherwise pass the gate
/// with wholly incomparable digests. The interpreter version is free — the
/// script already has `sys.version_info` — and catches the largest slice of
/// that blind spot.
///
/// `MAJOR.MINOR`, not the full patch: a patch bump does not change which
/// packages are installed, so including it would manufacture incomparability
/// where none exists.
const PYTHON_INSTALLED_INTERPRETER_KEY: &str = "python_installed_interpreter";

/// Half B: how many packages the digest was taken over. Present ONLY when an
/// inventory was actually read, so `0` means "measured, environment is empty"
/// and absence means "not measured".
const PYTHON_INSTALLED_COUNT_KEY: &str = "python_installed_count";

/// Half B: sha256 over the sorted `name==version` set actually installed.
const PYTHON_INSTALLED_DIGEST_KEY: &str = "python_installed_digest";

/// Budget for the installed-inventory probe.
///
/// Five times [`CAPTURE_PROBE_BUDGET`] on purpose. The three `--version` shells
/// that budget was sized for print a string and exit; the inventory script
/// starts an interpreter and walks every distribution's metadata in
/// site-packages, which is I/O-bound and scales with the environment. Sizing it
/// at 3s would not make the capture faster — it would make this key read
/// `probe_timeout` on exactly the large environments it most needs to measure,
/// which is a false negative dressed as a budget.
///
/// A budget is NOT the mitigation for a stalled child: [`run_bounded_capture`]
/// drains stdout concurrently and never pipes stderr, so a child cannot block
/// on a full buffer. Raising this number would have hidden that bug rather than
/// fixed it.
const PYTHON_INVENTORY_BUDGET: Duration = Duration::from_secs(15);

/// Hard cap on stdout captured by [`run_bounded_capture`].
///
/// The poll-then-read shape this replaced was self-limiting at the 64 KiB pipe
/// capacity — but only BECAUSE it deadlocked there. Removing the deadlock
/// removed the accident that bounded memory, so the bound has to be stated
/// explicitly or a `python` on PATH that is not the interpreter we expect (a
/// shim printing a banner in a loop, a wrapper dumping a log) can allocate
/// hundreds of megabytes inside a GUI process, on a fleet already running at
/// memory pressure.
///
/// 8 MiB is far above any real measurement — a 5,000-package inventory
/// serializes well under 1 MiB — and far below a size that matters here. A read
/// truncated at the cap yields invalid JSON, which lands on
/// `unparseable_output`: the honest answer, since a truncated inventory is not
/// an inventory.
const STDOUT_CAPTURE_LIMIT: u64 = 8 * 1024 * 1024;

/// PEP 503 name normalization, rendered for use as a section key.
///
/// PEP 503 lowercases and collapses every run of `-`, `_` and `.` to a single
/// separator; we emit `_` as that separator so the key reads like the rest of
/// the section. `Pillow`, `python-multipart` and `opencv_python.headless`
/// therefore become `pillow`, `python_multipart`, `opencv_python_headless` —
/// stable across two boxes that spell the same dependency differently, which
/// would otherwise read as permanent drift.
///
/// Collapsing runs is also what makes the `__` meta-key infix unforgeable (see
/// [`PYTHON_DEP_SOURCE_KEY`]). Any character outside `[a-z0-9]` that is not a
/// separator is dropped rather than passed through, so a key is always a safe
/// identifier.
fn normalize_python_dep_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_separator = false;
    for ch in raw.chars() {
        if matches!(ch, '-' | '_' | '.') {
            // Only remember the separator; emitting it is deferred so a
            // trailing run never lands in the key.
            pending_separator = !out.is_empty();
            continue;
        }
        if !ch.is_ascii_alphanumeric() {
            continue;
        }
        if pending_separator {
            out.push('_');
            pending_separator = false;
        }
        out.push(ch.to_ascii_lowercase());
    }
    out
}

// ---------------------------------------------------------------------------
// Half A — python_dep_*: what the project DECLARES (repo-derived)
// ---------------------------------------------------------------------------

/// Which source the `python_dep_*` declarations were read from — including
/// every way there could be none.
///
/// Every non-[`Self::Pyproject`] variant means NO declaration keys were emitted,
/// and each names a DIFFERENT reason. That distinction is the point: without it
/// "this box declares nothing different" and "this box was never read" are the
/// same wire state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PythonDepSource {
    /// Read and parsed, declarations taken from `[tool.poetry.dependencies]`.
    Pyproject,
    /// Read and parsed, declarations taken from PEP 621 `[project]
    /// dependencies`.
    ///
    /// A DISTINCT value from [`Self::Pyproject`] because the two dialects spell
    /// the same declaration differently (`^0.136` vs `>=0.136`). Collapsing
    /// them would show a fleet mid-migration as every key drifted, with the
    /// provenance key insisting both sides read the same thing.
    PyprojectPep621,
    /// Read and parsed, both tables populated: Poetry 2.x's hybrid layout. The
    /// values come from `[project].dependencies`; the poetry table held
    /// overrides. Distinct so a version difference traceable to an override is
    /// not mistaken for a plain declaration difference.
    PyprojectHybrid,
    /// The pyproject exists but could not be read or parsed as TOML. A distinct
    /// state from absent: the checkout is there, the file is not usable.
    PyprojectUnreadable,
    /// No `qontinui-web/backend/pyproject.toml` under the workspace root — e.g.
    /// a production box without the source checkout.
    PyprojectAbsent,
    /// The workspace root itself did not resolve, so no sibling path could even
    /// be formed. Distinct from [`Self::PyprojectAbsent`]: there the layout was
    /// known and the file was missing; here the layout is unknown.
    WorkspaceUnresolved,
}

impl PythonDepSource {
    /// The stable wire string carried in `versions.python_dep__source`.
    pub fn wire(self) -> &'static str {
        match self {
            Self::Pyproject => "pyproject",
            Self::PyprojectPep621 => "pyproject_pep621",
            Self::PyprojectHybrid => "pyproject_hybrid",
            Self::PyprojectUnreadable => "pyproject_unreadable",
            Self::PyprojectAbsent => "pyproject_absent",
            Self::WorkspaceUnresolved => "workspace_unresolved",
        }
    }
}

/// Which spelling of the manifest a declaration set came from.
///
/// Kept apart because the two spell the SAME declaration differently — poetry's
/// `^0.136` against PEP 621's `>=0.136` — so a fleet mid-migration would show
/// every key drifted with nothing to say why. This is the same comparability
/// question `probe_scope_kind` answers for toolchain versions, one layer down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclarationDialect {
    /// `[tool.poetry.dependencies]` — caret/tilde constraints.
    Poetry,
    /// PEP 621 `[project] dependencies` — PEP 508 requirement strings.
    Pep621,
    /// BOTH tables carry entries: Poetry 2.x's documented hybrid layout, where
    /// `[project].dependencies` is the real list and `[tool.poetry.dependencies]`
    /// holds source/constraint OVERRIDES for a subset of it.
    ///
    /// Its own value because neither of the others is honest here. Reporting
    /// `poetry` would name a table that is not the list; reporting `pep621`
    /// would hide that overrides exist and may explain a version difference.
    Hybrid,
}

/// The DIRECT dependency declarations of a parsed backend pyproject, as
/// `(normalized name, declared constraint)` sorted by name, plus WHICH dialect
/// they were read from.
///
/// Mirrors `node_dep_*` exactly: the value is the DECLARED RANGE as written in
/// the manifest (`^0.136`, `>=0.0.9`), not a resolved or installed version.
/// Half B is where installed reality lives; conflating the two under this
/// prefix is the failure the section header describes.
///
/// Poetry spells a dependency two ways and both are read: a bare string
/// (`fastapi = "^0.136"`) and a table carrying extras
/// (`uvicorn = {extras = ["standard"], version = "^0.38"}`), whose `version`
/// field is the constraint. A table WITHOUT a `version` (a `path`/`git` dep) has
/// no comparable constraint to publish, so it contributes no key rather than a
/// fabricated one.
///
/// ## `[project].dependencies` wins wherever it exists
///
/// Poetry 2.x supports a documented hybrid layout that keeps
/// `[tool.poetry.dependencies]` for source and constraint OVERRIDES while the
/// real dependency list lives in `[project].dependencies`. Preferring the
/// poetry table whenever it is non-empty would publish the override SUBSET and
/// drop the real list, while `python_dep__source` still reported the manifest
/// read successfully — this module's own silence-reads-as-success failure one
/// layer down. Selection therefore keys on `[project].dependencies`, and the
/// hybrid gets its own dialect rather than being reported as either pure form.
///
/// `python` is excluded: it is the interpreter constraint, already published as
/// `python_constraint`.
///
/// Deliberately NOT the dev group — same call `node_dep_*` makes by listing
/// three runtime packages rather than every `devDependency`.
fn python_declared_deps(pyproject: &toml::Value) -> (DeclarationDialect, Vec<(String, String)>) {
    let poetry = pyproject
        .get("tool")
        .and_then(|v| v.get("poetry"))
        .and_then(|v| v.get("dependencies"))
        .and_then(|v| v.as_table())
        .map(poetry_declared_deps)
        .unwrap_or_default();
    let pep621 = pyproject
        .get("project")
        .and_then(|v| v.get("dependencies"))
        .and_then(|v| v.as_array())
        .map(|items| pep621_declared_deps(items.as_slice()))
        .unwrap_or_default();

    // Selection is driven by `[project].dependencies` being non-empty, NOT by
    // the poetry table being empty. An earlier form fell through only when the
    // poetry table yielded nothing, which closed just the override-WITHOUT-
    // version case: a Poetry 2.x override that carries a version
    // (`torch = {version = "^2", source = "pytorch-cpu"}` — documented and
    // common) yields a one-entry vector, so the capture would publish that
    // single key, silently drop the real `[project]` list, and still report
    // "read fine". The real list wins wherever it exists.
    match (pep621.is_empty(), poetry.is_empty()) {
        (false, false) => (DeclarationDialect::Hybrid, drop_name_collisions(pep621)),
        (false, true) => (DeclarationDialect::Pep621, drop_name_collisions(pep621)),
        (true, false) => (DeclarationDialect::Poetry, drop_name_collisions(poetry)),
        // Neither table declared anything. Report the poetry dialect (the one
        // this backend uses) with an empty set rather than inventing a
        // "declares nothing" dialect — `python_dep__source` already
        // distinguishes "the file was read" from "there was no file".
        (true, true) => (DeclarationDialect::Poetry, Vec::new()),
    }
}

/// Drop every declaration whose NORMALIZED name is claimed more than once.
///
/// PEP 503 normalization and marker-stripping both collapse distinct
/// requirements onto one key: `redis>=5; python_version<'3.12'` and
/// `redis>=6; python_version>='3.12'` become two `redis` entries with different
/// constraints, and `put` is a map insert, so last-write-wins would publish one
/// conditional declaration as if it were the unconditional truth. There is no
/// single honest value for such a key, so it gets none — the same call the
/// poetry branch makes for a path dep: no key rather than a fabricated one.
///
/// Input is assumed sorted by name (both producers sort), so collisions are
/// adjacent.
fn drop_name_collisions(mut deps: Vec<(String, String)>) -> Vec<(String, String)> {
    deps.sort();
    deps.dedup();
    let mut out: Vec<(String, String)> = Vec::with_capacity(deps.len());
    let mut i = 0;
    while i < deps.len() {
        let run_end = deps[i..]
            .iter()
            .position(|(n, _)| *n != deps[i].0)
            .map_or(deps.len(), |off| i + off);
        if run_end - i == 1 {
            out.push(deps[i].clone());
        }
        i = run_end;
    }
    out
}

/// `[tool.poetry.dependencies]` → `(normalized name, declared constraint)`.
fn poetry_declared_deps(table: &toml::map::Map<String, toml::Value>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (raw_name, spec) in table {
        if raw_name == "python" {
            continue;
        }
        let constraint = match spec {
            toml::Value::String(s) => Some(s.as_str()),
            toml::Value::Table(t) => t.get("version").and_then(|v| v.as_str()),
            _ => None,
        };
        let (Some(constraint), name) = (constraint, normalize_python_dep_name(raw_name)) else {
            continue;
        };
        if name.is_empty() || constraint.is_empty() {
            continue;
        }
        out.push((name, constraint.to_string()));
    }
    out.sort();
    out
}

/// PEP 621 `[project] dependencies` → `(normalized name, declared constraint)`.
///
/// `dependencies = ["fastapi>=0.136", "redis[hiredis] ~= 5.0"]`. The NAME is
/// everything before the first extras bracket, version specifier, environment
/// marker or whitespace; the rest, minus the extras, is the constraint. A bare
/// requirement has no specifier, and `*` — poetry's own spelling for "any
/// version" — is the honest rendering where an empty string would read as a
/// missing value.
///
/// ## Direct-reference (`@`) requirements are DROPPED
///
/// PEP 508 allows `name @ <url>` — `qontinui-schemas @ file:///D:/...`,
/// `pkg @ git+ssh://git@host/repo`. Three reasons none of them may be
/// published, any one of which is sufficient:
///
/// 1. It is not a version constraint, so it is the same case the poetry branch
///    already refuses: a `path`/`git` dep contributes no key rather than a
///    fabricated one. Publishing it here would make the two dialects disagree
///    about the same dependency.
/// 2. A `file://` URL is a machine-local ABSOLUTE PATH. This module drops those
///    structurally everywhere else; letting one onto the wire through a
///    requirement string is the same leak by a different door, and it would read
///    as permanent drift between any two boxes besides.
/// 3. A `git+ssh://user@host/...` URL can carry USERINFO, and it would reach the
///    section without passing [`sanitize_url`] — the function this file calls
///    the single choke point that guarantees a credential cannot leak. A second
///    path onto the wire that bypasses the choke point defeats the choke point.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn pep621_declared_deps(items: &[toml::Value]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for req in items.iter().filter_map(|v| v.as_str()) {
        // Environment markers describe WHEN the dep applies, not which version,
        // so they are dropped before splitting.
        let req = req.split(';').next().unwrap_or("").trim();
        // Direct references are dropped whole — see the doc above. Checked
        // BEFORE splitting, because `@` can appear inside the URL too.
        if req.contains('@') {
            continue;
        }
        let split_at = req.find(|c: char| {
            c.is_whitespace() || matches!(c, '[' | '(' | '<' | '>' | '=' | '!' | '~')
        });
        let (raw_name, rest) = match split_at {
            Some(i) => (&req[..i], req[i..].trim()),
            None => (req, ""),
        };
        let name = normalize_python_dep_name(raw_name);
        if name.is_empty() || name == "python" {
            continue;
        }
        // Drop an extras group (`[hiredis]`) — it is not a version.
        let constraint = match rest.strip_prefix('[') {
            Some(after) => after.split(']').nth(1).unwrap_or("").trim(),
            None => rest,
        };
        let constraint = if constraint.is_empty() {
            "*"
        } else {
            constraint
        };
        out.push((name, constraint.to_string()));
    }
    out.sort();
    out
}

/// Resolve Half A from a workspace root. Pure over the filesystem layout (no
/// environment reads), so every rung — including each "read nothing, and here
/// is why" — is testable against a synthetic tree.
fn resolve_python_declared(
    workspace_root: Option<&Path>,
) -> (PythonDepSource, Vec<(String, String)>) {
    let Some(root) = workspace_root else {
        return (PythonDepSource::WorkspaceUnresolved, Vec::new());
    };
    let Some(path) = web_backend_pyproject(root) else {
        return (PythonDepSource::PyprojectAbsent, Vec::new());
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (PythonDepSource::PyprojectUnreadable, Vec::new());
    };
    let Ok(parsed) = toml::from_str::<toml::Value>(&text) else {
        return (PythonDepSource::PyprojectUnreadable, Vec::new());
    };
    let (dialect, declared) = python_declared_deps(&parsed);
    let source = match dialect {
        DeclarationDialect::Poetry => PythonDepSource::Pyproject,
        DeclarationDialect::Pep621 => PythonDepSource::PyprojectPep621,
        DeclarationDialect::Hybrid => PythonDepSource::PyprojectHybrid,
    };
    (source, declared)
}

/// Write Half A into the section.
fn put_python_declared_deps(section: &mut Section, workspace_root: Option<&Path>) {
    let (source, declared) = resolve_python_declared(workspace_root);
    for (name, constraint) in declared {
        put(section, &format!("python_dep_{name}"), constraint);
    }
    // Written LAST, and unconditionally. Last so the no-forge invariant holds
    // STRUCTURALLY — this write cannot be overwritten by a package-derived key
    // even if normalization were ever weakened — rather than resting on the
    // proof that no package name can produce the `__` infix. Unconditionally
    // because it is what makes an empty result a stated observation rather than
    // an absent one, the same role `repos_scope_kind` plays in
    // [`collect_repos`].
    put(section, PYTHON_DEP_SOURCE_KEY, source.wire());
}

// ---------------------------------------------------------------------------
// Half B — python_installed_*: what is actually INSTALLED (NOT derived)
// ---------------------------------------------------------------------------
//
// ## Which environment this measures, and the guarantee it can give
//
// The interpreter is resolved from the INHERITED PATH. That is a real
// limitation and it is the same defect class [`resolve_probe_scope`] documents
// for the cwd: what gets measured becomes a function of how the runner process
// was launched. A runner started from an activated venv resolves that venv's
// `python`; the same runner restarted from a plain shell resolves the global
// one. The three `--version` shells have always had this sensitivity, but it
// stayed latent because a venv and a global interpreter usually report the same
// `3.12.x`. A sha256 over a whole package set does not stay latent — it differs
// every time — and it lands on the one key family deliberately excluded from
// the derived classification, i.e. the family that drives `in_sync`.
//
// The runner cannot make PATH deterministic without pinning an interpreter
// path, which is exactly the machine-local configuration this module refuses to
// put on the wire. So the guarantee is the [`ProbeScopeKind`] one instead:
// **publish the comparability marker beside the measurement, sourced from the
// same observation, and require consumers to gate on it.**
//
// [`PYTHON_INSTALLED_ENV_KIND_KEY`] is that gate. It is NOT decoration beside
// the digest — it is the statement of whether two digests may be compared at
// all. A consumer that compares digests across differing `env_kind` values is
// reading incomparable numbers, exactly as `apply_versions`'s `scope_mismatch`
// refuses a `versions` apply across differing `probe_scope_kind`.
//
// Crucially the marker comes from the INTERPRETER ITSELF (`sys.prefix !=
// sys.base_prefix`), not from the `VIRTUAL_ENV` environment variable. That
// variable is set by shell ACTIVATION, so it is both false-negative (a runner
// launched with an absolute venv interpreter and no activation) and
// false-positive (an activated shell whose PATH resolution then lands
// elsewhere). Reading it would have described the launching shell while the
// digest described some other interpreter — a marker that can disagree with the
// thing it certifies is worse than none. One probe, one interpreter, both
// facts.
//
// ### Residual, stated because it is not closed
//
// The gate makes the incomparability VISIBLE and refusable; it does not make
// the measurement launch-independent. Two boxes that both resolve a venv report
// `env_kind = venv` and their digests will still be compared, even though they
// are different venvs. Closing that needs a declared interpreter (an operator
// setting, resolved like `scope_root`) — deliberately out of scope here, and
// noted so the next change does not mistake the gate for a full fix.

/// The outcome of a bounded subprocess whose FULL stdout we need.
///
/// [`version_of_within`] cannot serve here: it returns all of stdout's first
/// line only, and Half B needs the whole document. Both need the failure modes
/// kept apart, because each is a different provenance answer and "could not
/// measure" must never render as "measured, found nothing".
///
/// Named `CaptureOutcome`, not `ProbeOutcome`: this module already has a
/// [`ProbeOutcome`], the `--version` probe's three-way verdict, and the two are
/// NOT the same quantity — that one distinguishes "unmeasured" from "absent"
/// for a single version string, this one reports how a full-stdout capture
/// ended. Sharing a name would make the pair unrepresentable in one module and,
/// worse, invite a future reader to treat a `TimedOut` here as the same
/// established fact the version probe earns with a confirming retry.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CaptureOutcome {
    /// The process exited 0. Carries all of stdout.
    Ok(String),
    /// The process could not be started — the command is not on PATH.
    SpawnFailed,
    /// The process ran and exited non-zero.
    NonZeroExit,
    /// The process outlived its budget and was killed.
    TimedOut,
}

/// Run a bounded subprocess and capture its FULL stdout, keeping the failure
/// modes apart.
///
/// ## Why this does NOT reuse [`version_of_within`]'s poll-then-read shape
///
/// That shape is safe for a `--version` probe and unsafe here. It leaves both
/// pipes attached and reads them only AFTER `try_wait` reports exit, so the
/// child must exit before a single byte is drained. A pipe holds 64 KiB
/// (`PIPE_BUFFER_CAPACITY` in std's `child_pipe.rs`; the same order on Linux):
/// once the child fills it, the child blocks in `write`, never exits,
/// `try_wait` never returns `Some`, and the budget expires. The probe then
/// reports [`CaptureOutcome::TimedOut`] — a stall misreported as a slow
/// environment, and worst on the LARGE environments Half B most needs to
/// measure. `version_of_within` escapes this only because a version string is
/// bytes, not kilobytes.
///
/// Two fixes, both load-bearing:
///
/// 1. **stderr is `Stdio::null()`.** Nothing in this function consumes stderr,
///    and an undrained pipe is a deadlock waiting for a noisy child. A python
///    with leftover partial installs emits one `Ignoring invalid distribution`
///    warning per bad dist and can fill 64 KiB on its own.
/// 2. **stdout is drained by a reader thread** that runs concurrently with the
///    wait loop, so the child can never block on a full buffer.
///
/// ## The reader is NEVER joined — it reports over a channel with a deadline
///
/// Joining it would have been a worse bug than the deadlock it replaced.
/// `child.kill()` terminates only the DIRECT child; a grandchild that inherited
/// the stdout handle keeps the write end open, so `read_to_string` never
/// returns and a `join()` blocks with NO bound. On Windows that is the ordinary
/// case rather than an exotic one: pyenv-win installs `python.bat`/`python.exe`
/// shims, the Microsoft Store ships a `python.exe` app-execution alias that
/// re-launches, and conda and other wrapper launchers all interpose a process.
///
/// The blast radius is what makes it unacceptable: [`collect_versions`] is
/// synchronous inside the async `build_envelope`, awaited from the periodic
/// task in `env_agent::mod`. An unbounded block there permanently consumes a
/// tokio worker and the env-capture loop never ticks again — silently, with no
/// log and no `probe_timeout` — recoverable only by restarting the runner,
/// which fleet policy forbids.
///
/// So the reader hands its buffer back over an `mpsc` channel and every read of
/// that channel is a `recv_timeout` against the SAME deadline as the wait loop.
/// On expiry the [`std::thread::JoinHandle`] is simply dropped: the thread
/// detaches and exits on its own when the pipe finally closes.
///
/// Residual, stated: a detached reader can outlive the call while a grandchild
/// holds the pipe. It costs one thread and at most [`STDOUT_CAPTURE_LIMIT`]
/// bytes, and it does NOT block the capture loop, the tokio worker, or the next
/// capture. Reaping it would need a process-tree kill, which fleet policy
/// forbids.
fn run_bounded_capture(
    cmd: &str,
    args: &[&str],
    cwd: Option<&Path>,
    budget: Duration,
) -> CaptureOutcome {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Instant;

    let started = Instant::now();
    let mut command = crate::process_helpers::no_window(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // Never piped: see the doc above. An unconsumed pipe is a deadlock.
        .stderr(Stdio::null());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let Ok(mut child) = command.spawn() else {
        return CaptureOutcome::SpawnFailed;
    };
    let Some(mut stdout) = child.stdout.take() else {
        // Cannot happen with `Stdio::piped()`, but reporting a failed
        // measurement is the only honest answer if it ever does.
        let _ = child.kill();
        let _ = child.wait();
        return CaptureOutcome::NonZeroExit;
    };

    // Drains CONCURRENTLY with the wait loop below — this is what keeps the
    // child from blocking on a full pipe. The handle is deliberately DROPPED
    // rather than bound to a name: there is no join anywhere in this function,
    // by design (see the doc above).
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut buf = String::new();
        // Capped: an uncapped read is an unbounded allocation inside a GUI
        // process. See `STDOUT_CAPTURE_LIMIT`.
        let _ = stdout.take(STDOUT_CAPTURE_LIMIT).read_to_string(&mut buf);
        // The receiver is gone whenever we already gave up; that is expected.
        let _ = tx.send(buf);
    });

    let deadline = started + budget;
    let remaining = |deadline: Instant| deadline.saturating_duration_since(Instant::now());
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return CaptureOutcome::NonZeroExit;
                }
                // Bounded even on the success path: a fast-exiting shim whose
                // grandchild still holds the pipe is the classic shape, and it
                // reaches HERE, not the timeout arm.
                return match rx.recv_timeout(remaining(deadline)) {
                    Ok(out) => CaptureOutcome::Ok(out),
                    // Exited cleanly but its output never arrived in budget.
                    // No measurement was obtained, so say so.
                    Err(_) => CaptureOutcome::TimedOut,
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return CaptureOutcome::TimedOut;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            // A `try_wait` error means we lost track of the child; treat it as
            // a failed measurement rather than an empty one.
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return CaptureOutcome::NonZeroExit;
            }
        }
    }
}

/// The inventory probe: a stdlib-only python script printing ONE compact JSON
/// document carrying both facts Half B needs.
///
/// ## Why not `pip list --format=json`
///
/// Three reasons, in order of weight:
///
/// 1. **It cannot certify its own environment.** The venv marker has to come
///    from the same interpreter that produced the inventory, or the two can
///    disagree — see the section header. `sys.prefix`/`sys.base_prefix` are
///    available only from inside the interpreter.
/// 2. **pip need not be installed.** `importlib.metadata` is stdlib since 3.8,
///    and the backend requires >=3.12, so this reads the same install database
///    pip would with strictly fewer preconditions.
/// 3. **pip is chatty on stderr**, which this probe discards; a quiet probe is
///    easier to reason about than one whose diagnostics vanish.
///
/// Names are emitted raw and normalized on the Rust side, so ONE normalizer
/// ([`normalize_python_dep_name`]) governs both halves and they cannot drift.
///
/// `n not in p` keeps the FIRST distribution seen for a name. `distributions()`
/// walks `sys.path` in order and an `import` resolves to the first match, so
/// first-wins is the version that would actually be imported; last-wins would
/// have recorded the shadowed loser.
///
/// `py` carries `sys.version_info[:2]` from the same invocation, so the
/// interpreter identity cannot disagree with the inventory it labels — the same
/// reason the venv flag is read here rather than from the environment.
const PYTHON_INVENTORY_SCRIPT: &str = "import json,sys\n\
     from importlib.metadata import distributions\n\
     p={}\n\
     for d in distributions():\n\
     \x20   try:\n\
     \x20       n=d.metadata['Name']; v=d.version\n\
     \x20   except Exception:\n\
     \x20       continue\n\
     \x20   if n and v and n not in p: p[n]=v\n\
     json.dump({'venv':sys.prefix!=sys.base_prefix,\
     'py':'%d.%d'%sys.version_info[:2],'packages':p},sys.stdout)\n";

/// HOW the installed inventory was obtained — and, when it was not, why.
///
/// Only [`Self::Measured`] carries a measurement. Every other variant means the
/// count and digest keys are ABSENT, so an unmeasured box can never be read as
/// an empty one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PythonInventoryProbe {
    /// The interpreter ran the inventory script and its output parsed.
    Measured,
    /// The resolved probe scope is not a usable directory, so no probe could be
    /// started there. Distinct from [`Self::PythonAbsent`]: nothing was learned
    /// about python at all, and labelling it "python absent" would assert
    /// something this rung never tested. (`resolve_probe_scope` normally
    /// guarantees an existing directory, so this is a defence-in-depth rung.)
    ScopeUnusable,
    /// No `python` on PATH in the resolved scope — nothing to inventory.
    PythonAbsent,
    /// `python` ran and exited non-zero: no `importlib.metadata`, a broken
    /// install, or a sandbox refusing the read.
    ProbeFailed,
    /// The probe outlived [`PYTHON_INVENTORY_BUDGET`] and was killed. NOT an
    /// empty environment. Since [`run_bounded_capture`] drains stdout
    /// concurrently and discards stderr, this can no longer mean "the child
    /// filled a pipe and stalled" — it means genuinely slow, so a box reporting
    /// it is worth looking at rather than explaining away.
    ProbeTimeout,
    /// The interpreter exited 0 but its output was not the document we can
    /// read. A changed contract, not an empty environment.
    UnparseableOutput,
}

impl PythonInventoryProbe {
    /// The stable wire string carried in `versions.python_installed_probe`.
    pub fn wire(self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::ScopeUnusable => "scope_unusable",
            Self::PythonAbsent => "python_absent",
            Self::ProbeFailed => "probe_failed",
            Self::ProbeTimeout => "probe_timeout",
            Self::UnparseableOutput => "unparseable_output",
        }
    }
}

/// WHICH kind of python environment the inventory was taken from — the
/// comparability gate. See the section header: two digests may only be compared
/// when these agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PythonEnvKind {
    /// `sys.prefix != sys.base_prefix` — a virtual environment.
    Venv,
    /// `sys.prefix == sys.base_prefix`. Named `NotVenv`, and emitted as
    /// `not_venv`, because that is ALL it means.
    ///
    /// It was called `system`, which read as "the box's one system python" and
    /// invited exactly the over-reading this gate exists to prevent. A conda
    /// environment is not a venv (`base` and named envs alike satisfy
    /// `sys.prefix == sys.base_prefix`); neither is a pyenv-managed install,
    /// nor a second system python. All of them land here, so this value on its
    /// own certifies far less than a reader would assume — which is why
    /// [`PYTHON_INSTALLED_INTERPRETER_KEY`] is published beside it.
    NotVenv,
    /// Nothing was measured, so the environment was never identified. NOT a
    /// synonym for `not_venv`: claiming a kind we did not observe is the
    /// failure this whole module is built against.
    Unknown,
}

impl PythonEnvKind {
    /// The stable wire string carried in `versions.python_installed_env_kind`.
    pub fn wire(self) -> &'static str {
        match self {
            Self::Venv => "venv",
            Self::NotVenv => "not_venv",
            Self::Unknown => "unknown",
        }
    }
}

/// A resolved installed-package inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PythonInventory {
    probe: PythonInventoryProbe,
    /// The comparability gate. [`PythonEnvKind::Unknown`] whenever nothing was
    /// measured.
    env_kind: PythonEnvKind,
    /// The interpreter's `MAJOR.MINOR`, or `None` when nothing was measured —
    /// never a guess.
    interpreter: Option<String>,
    /// `(digest, package_count)`. `Some` iff an inventory was actually read —
    /// so `Some(_, 0)` is "measured, environment is empty" and `None` is "not
    /// measured".
    measured: Option<(String, usize)>,
}

impl PythonInventory {
    /// An inventory that measured nothing, for the stated `probe` reason.
    fn nothing(probe: PythonInventoryProbe) -> Self {
        Self {
            probe,
            env_kind: PythonEnvKind::Unknown,
            interpreter: None,
            measured: None,
        }
    }
}

/// Parse the inventory script's JSON into `(env kind, normalized sorted set)`.
///
/// Returns `None` when the document is not the object we emit — a changed
/// contract, which must not render as an empty environment. `venv` is required
/// rather than defaulted: defaulting it would invent a comparability verdict.
///
/// Names go through [`normalize_python_dep_name`] so two boxes spelling the
/// same distribution differently (`Pillow` vs `pillow`) do not read as drift.
///
/// ## A normalized-name collision here PICKS; Half A DROPS
///
/// The script already keeps the first distribution per raw name (the one an
/// `import` would resolve to). What can still collide is two DIFFERENT raw
/// names normalizing together — `Foo-Bar` and `foo_bar` both installed — and
/// this keeps the first in sorted order via `or_insert`.
///
/// That is deliberately the opposite of `drop_name_collisions` in Half A, and
/// the asymmetry is not an oversight. Half A publishes one key per declaration,
/// so an ambiguous key would state a falsehood about a specific dependency and
/// is better absent. Half B publishes a DIGEST: dropping an entry would silently
/// change the measured set for every consumer, whereas picking deterministically
/// keeps the digest a stable function of what is installed. Determinism comes
/// from the `BTreeMap` ordering, not from the input order.
fn parse_inventory_json(text: &str) -> Option<PythonInventory> {
    let parsed: Value = serde_json::from_str(text).ok()?;
    let env_kind = match parsed.get("venv")?.as_bool()? {
        true => PythonEnvKind::Venv,
        false => PythonEnvKind::NotVenv,
    };
    // Required, not defaulted: a missing field means the contract changed, and
    // inventing an interpreter identity would forge half the gate.
    let interpreter = parsed.get("py")?.as_str()?.to_string();
    let packages = parsed.get("packages")?.as_object()?;
    let mut seen: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    // Walk the raw names SORTED: with serde_json's `preserve_order` on (see
    // `util::json_canon`) the object iterates in pip's output order, which
    // would make the collision winner — and so the digest — order-dependent.
    let mut raw: Vec<(&String, &Value)> = packages.iter().collect();
    raw.sort_by(|a, b| a.0.cmp(b.0));
    for (name, version) in raw {
        let Some(version) = version.as_str() else {
            continue;
        };
        let normalized = normalize_python_dep_name(name);
        if normalized.is_empty() || version.is_empty() {
            continue;
        }
        // `or_insert`, not `insert`: first-in-sorted-order wins. See the
        // collision note above — this must not depend on iteration order.
        seen.entry(normalized)
            .or_insert_with(|| version.to_string());
    }
    let packages: Vec<(String, String)> = seen.into_iter().collect();
    Some(PythonInventory {
        probe: PythonInventoryProbe::Measured,
        env_kind,
        interpreter: Some(interpreter),
        measured: Some((python_package_set_digest(&packages), packages.len())),
    })
}

/// sha256 over a package set, rendered as lowercase hex.
///
/// Fields are LENGTH-PREFIXED rather than joined with separators. A `name==ver`
/// rendering is ambiguous the moment a version contains the framing bytes: two
/// different sets could hash the same, which on a key whose entire job is "are
/// these identical" is the one bug that cannot be noticed by reading the
/// output. Length prefixes make the encoding injective for any byte content.
///
/// Input order is the `BTreeMap`'s in [`parse_inventory_json`], so the digest is
/// a pure function of the SET and cannot move because the interpreter enumerated
/// site-packages in a different order. Full 64-hex, not truncated.
fn python_package_set_digest(packages: &[(String, String)]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for (name, version) in packages {
        hasher.update((name.len() as u64).to_le_bytes());
        hasher.update(name.as_bytes());
        hasher.update((version.len() as u64).to_le_bytes());
        hasher.update(version.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Turn a probe outcome into an inventory. Pure, so every rung — including all
/// the unmeasurable ones — is testable without spawning anything.
fn inventory_from_outcome(outcome: CaptureOutcome) -> PythonInventory {
    match outcome {
        CaptureOutcome::SpawnFailed => PythonInventory::nothing(PythonInventoryProbe::PythonAbsent),
        CaptureOutcome::NonZeroExit => PythonInventory::nothing(PythonInventoryProbe::ProbeFailed),
        CaptureOutcome::TimedOut => PythonInventory::nothing(PythonInventoryProbe::ProbeTimeout),
        CaptureOutcome::Ok(stdout) => parse_inventory_json(&stdout)
            .unwrap_or_else(|| PythonInventory::nothing(PythonInventoryProbe::UnparseableOutput)),
    }
}

/// Write Half B into the section.
///
/// The probe runs in the SAME resolved scope as the `python` version key, so
/// the interpreter inventoried here is the one that key reports. No interpreter
/// path is emitted: it is machine-local and incomparable, the same reason
/// [`ProbeScopeKind`] publishes a kind rather than a path.
fn put_python_installed(section: &mut Section, scope: &ProbeScope) {
    // Guarded rather than left to the spawn: a bad cwd and a missing
    // interpreter both surface as a spawn error, and reporting "python absent"
    // for an unusable directory would assert something never tested.
    let inventory = match scope.root.as_deref() {
        Some(root) if !root.is_dir() => {
            PythonInventory::nothing(PythonInventoryProbe::ScopeUnusable)
        }
        root => inventory_from_outcome(run_bounded_capture(
            "python",
            &["-c", PYTHON_INVENTORY_SCRIPT],
            root,
            PYTHON_INVENTORY_BUDGET,
        )),
    };

    // Written UNCONDITIONALLY: these three are what make an unmeasurable box a
    // stated observation instead of a silent one.
    put(section, PYTHON_INSTALLED_PROBE_KEY, inventory.probe.wire());
    put(section, PYTHON_INSTALLED_SCOPE_KEY, scope.kind.wire());
    put(
        section,
        PYTHON_INSTALLED_ENV_KIND_KEY,
        inventory.env_kind.wire(),
    );

    // Absent rather than guessed when nothing was measured — the same rule the
    // count and digest follow.
    if let Some(interpreter) = inventory.interpreter {
        put(section, PYTHON_INSTALLED_INTERPRETER_KEY, interpreter);
    }
    if let Some((digest, count)) = inventory.measured {
        put(section, PYTHON_INSTALLED_DIGEST_KEY, digest);
        put(section, PYTHON_INSTALLED_COUNT_KEY, count.to_string());
    }
}

/// [`collect_versions`]'s result: the section, plus the keys in it this capture
/// could not MEASURE.
///
/// The unknown set is a PARALLEL per-key set, deliberately not a value-shape
/// change. Every section value is a `Value::String` by envelope contract (see
/// this module's header), and the pull's diff drops any non-string value
/// silently — so promoting a value to `{value, status}` would make the key
/// vanish from the diff entirely, turning a loud bug into a quiet one. A
/// sentinel string is no better: canonical holds `1.82.0`, this box would hold
/// `"<unknown>"`, and the diff yields `Differs`, which is also actionable. It
/// mirrors the server's `derived_keys` set instead, which the plan already knows
/// how to report-but-never-act-on.
#[derive(Debug)]
pub struct VersionsCapture {
    /// The section, exactly as before: string values only, absent keys allowed.
    pub section: Section,
    /// Keys whose probe timed out (`ProbeOutcome::TimedOut`). NOT the keys that
    /// failed — a spawn error or a non-zero exit is a genuine "not installed
    /// here" and must keep classifying as missing, so an apply can still fix it.
    pub unknown_keys: BTreeSet<String>,
}

impl VersionsCapture {
    /// A capture that measured NOTHING — the degrade for a collector that did
    /// not complete at all.
    ///
    /// Deliberately empty on BOTH halves: the empty section is dropped by the
    /// envelope's isolation driver, so the pull sees "no local data for this
    /// section" (un-comparable) rather than a section full of absent keys, and
    /// an empty `unknown_keys` cannot claim we established anything either.
    pub fn empty() -> Self {
        Self {
            section: Section::new(),
            unknown_keys: BTreeSet::new(),
        }
    }
}

/// Collect the `versions` section: this binary's own crate + tauri versions,
/// node deps from this repo's own `package.json` under the workspace root,
/// python from the web-backend pyproject.toml, the `python_dep_*` DECLARED
/// constraints from that same manifest (no lockfile is read, and these are
/// constraints — not pins, and not installed versions; the whole reason Half B
/// exists is that a declaration cannot tell you what is installed), the
/// `python_installed_*` inventory of the live interpreter, plus bounded
/// `--version` shells where the tools resolve. Missing inputs → key absent,
/// never an error — with the stated exception of the two provenance keys
/// `python_dep__source` and `python_installed_probe`, written on every rung
/// precisely so "measured nothing" cannot look like "found no difference".
///
/// A toolchain probe that survives the whole confirmation ladder in
/// [`version_of_confirmed`] without answering still omits its key (the section's
/// value contract has no room to say otherwise) but also RECORDS it in
/// [`VersionsCapture::unknown_keys`], so the consumer can tell "we could not
/// measure this" from "this box does not have it". Only a probe that ran to a
/// definite answer — or a resolved binary that proved itself a stub — puts a key
/// on the missing side of that line.
pub fn collect_versions() -> VersionsCapture {
    let mut section = Section::new();
    let mut unknown_keys = BTreeSet::new();

    put_binary_versions(&mut section);

    // An unresolved workspace root omits the sibling-tree keys rather than
    // guessing at a layout — see the workspace-root bridge above. This section
    // reads only the PATH; the resolution's kind is `repos`' provenance, not
    // this section's (which carries `probe_scope_kind` for the toolchain scope
    // instead — a different quantity, see `collect_repos`).
    let root = workspace_root().into_root();
    if let Some(root) = &root {
        put_sibling_tree_versions(&mut section, root);
    }

    // Half A. NOT inside the `if let` above, deliberately: the `python_dep_*`
    // family carries its own provenance key and that key must be written on
    // EVERY rung — including "the workspace root did not resolve", which is
    // exactly the case where staying silent would let an unread box look like
    // one that agrees with canonical. See the section header above.
    put_python_declared_deps(&mut section, root.as_deref());

    // ---- bounded `--version` shells (optional; see the budget constants) ----
    //
    // These are the ONLY keys in this section that describe the box rather than
    // the source tree the binary was built from, and (post web #808 / runner
    // #818 derived-key filtering) the only ones a P2b apply can move. They all
    // run in the DECLARED scope root so the answer does not depend on how the
    // runner process was launched.
    //
    // The tool list is NOT re-spelled here. `apply_versions::APPLIABLE_TOOLS` is
    // the existing owner of "which keys does this runner treat as observed
    // toolchain versions", and it already supplies both halves this loop needs
    // (`key()` and `command()`). A fourth hardcoded copy would drift, and drift
    // here means a probed tool whose timeout is never recorded as unmeasured —
    // i.e. a silent regression to the very defect this path fixes.
    let scope = probe_scope();
    // Capture PROVENANCE. The three keys below are only comparable across boxes
    // that measured the same KIND of scope; without this the drift oracle
    // silently compares a project tree's toolchain against another box's
    // default one and calls the difference drift. The runner's `versions` apply
    // refuses on a mismatch rather than installing a version that was observed
    // somewhere else. The PATH is deliberately NOT emitted: it differs between
    // any two boxes while meaning the same thing, and it is operator-local.
    put(&mut section, "probe_scope_kind", scope.kind.wire());

    // Half B — the installed-package inventory. Runs in the SAME resolved scope
    // as the three shells below, so the interpreter it inventories is the one
    // the `python` key reports. It publishes its OWN scope key rather than
    // relying on `probe_scope_kind` above, because that one is server-classified
    // derived and an incomparability difference must not be swallowed at `info`
    // — see the section header.
    put_python_installed(&mut section, &scope);

    let scope = scope.root;
    let scope_ref = scope.as_deref();
    for tool in super::apply_versions::APPLIABLE_TOOLS {
        let key = tool.key();
        let outcome = version_of(tool.command(), &["--version"], scope_ref);
        if record_probe_outcome(&mut section, &mut unknown_keys, key, outcome) {
            // WARN rather than debug: a box that routinely lands here is a box
            // whose `versions` drift report is partly blind, and the only other
            // trace of it is the (additive, easily-ignored) envelope field.
            warn!(
                "{}",
                unknown_streak_message(
                    key,
                    record_unknown_streak(key),
                    super::capture_interval_secs()
                )
            );
        } else {
            clear_unknown_streak(key);
        }
    }

    VersionsCapture {
        section,
        unknown_keys,
    }
}

// ============================================================================
// repos — which repositories this box has cloned
// ============================================================================
//
// The section answers "which repositories does this environment require", so a
// developer is TOLD which ones they are missing (with the clone URL) instead of
// discovering it by hand. Plan `2026-08-06-devenv-repos-section`, P1.
//
// ## The anchor is the workspace root, NOT the probe scope
//
// `probe_scope_root` resolves where the toolchain `--version` shells run, and
// its fallback rung is the HOME directory — deliberately, because "the box's
// default toolchain" is what a shim-based manager answers outside any project
// tree. On a box that declares no `scope_root` that is `~`, which holds no
// checkouts at all: enumerating there would emit an empty section, `add_section`
// would drop it, and the twin would be told nothing about repositories on the
// very machine that needed telling. `workspace_root` is the resolution that
// answers "where do the repo checkouts live", and it is the one used here.
//
// ## Depth 1, and not as an approximation
//
// Every repo that matters is a depth-1 child of the workspace root, because the
// repos in this project depend on each other by RELATIVE path
// (`src-tauri/Cargo.toml`'s `../../qontinui-schemas/rust`,
// `generate_types.sh`'s `$PROJECT_ROOT/../../qontinui-schemas`). A checkout
// somewhere else cannot satisfy those, so reporting it as present would be
// wrong, not generous. Recursing would also descend into `_wt/`,
// `agent-worktrees/`, `node_modules/` and `target/` for nothing.

/// How many depth-1 entries to examine before giving up.
///
/// Not a performance knob — a runaway guard. The operator box carries 624
/// depth-1 entries under its workspace root, so the real cost is bounded and
/// small; this exists so a root that accidentally resolves somewhere enormous
/// (a home directory, a drive root) cannot stall a capture that runs on a
/// 15-minute loop. Exceeding it WARNs rather than truncating silently.
const REPO_SCAN_ENTRY_BUDGET: usize = 4096;

/// The provenance key: WHICH KIND of workspace-root resolution these repo
/// observations were taken under.
pub(crate) const REPOS_SCOPE_KEY: &str = "repos_scope_kind";

/// The workspace root, for the `repos` APPLY.
///
/// The same door the capture reads, exposed deliberately rather than letting
/// `apply_repos` resolve its own: the apply must clone into the root the capture
/// enumerated, or it would report against one tree and write into another — and
/// the drift would never clear no matter how many times it ran.
pub(crate) fn workspace_root_for_apply() -> qontinui_types::paths::WorkspaceRoot {
    workspace_root()
}

/// Read `origin` from a checkout at `dir`, returning its canonical secret-free
/// URL. `None` when the directory is not a canonical checkout, is a linked
/// worktree, has no `origin`, or has an unparseable one.
///
/// Uses `git2` (already a dependency, and already how this crate opens
/// repositories in `agent_worktree` and `trigger_system`) rather than shelling
/// `git`: capture runs on a 15-minute loop over hundreds of directories, and a
/// process spawn per directory is the one cost that would make this collector
/// too expensive to run.
fn origin_of_checkout(dir: &Path) -> Result<Option<String>, String> {
    let repo = git2::Repository::open(dir).map_err(|e| e.message().to_string())?;

    // A linked worktree is NOT an independent clone: it shares its canonical
    // checkout's object store and dies with it. Reporting one as "this repo is
    // present" would tell a developer they have something they do not. On the
    // operator box these outnumber canonical checkouts 239 to 37, so this is
    // the common case rather than an edge one.
    if repo.is_worktree() {
        return Ok(None);
    }

    let remote = match repo.find_remote("origin") {
        Ok(r) => r,
        // No `origin` is a legitimate state (a local-only scratch repo), not a
        // failure — distinguish it from an unparseable one so only the latter
        // WARNs.
        Err(_) => return Ok(None),
    };
    let Some(url) = remote.url() else {
        return Err("origin has no UTF-8 url".to_string());
    };
    match sanitize_git_remote(url) {
        Some(canonical) => Ok(Some(canonical)),
        // Deliberately an Err, not a silent None: an unparseable remote is the
        // exact shape of failure that once cost the `services` section its
        // `database_url` key — a quiet `None` that read downstream as "in
        // sync". (That key is retired as of P4; the lesson is not.) The caller
        // WARNs; it never drops it quietly.
        None => Err(format!(
            "origin url is not a recognisable git remote ({} chars)",
            url.len()
        )),
    }
}

/// Pure core of [`collect_repos`]: enumerate depth-1 checkouts under `root` and
/// emit one `repo_<owner>_<name>` → canonical-URL key each.
///
/// `owner_allowlist` filters by the remote's owner segment. An EMPTY allowlist
/// means "no filter" — the honest reading of an unconfigured environment, since
/// an empty allowlist that suppressed everything would make an unconfigured box
/// publish silence, and silence is what this whole section exists to end.
///
/// Injected inputs and no environment reads, so it is testable against a
/// synthetic tree — the same split `resolve_probe_scope` uses.
fn collect_repos_under(root: &Path, owner_allowlist: &[String]) -> Section {
    let mut section = Section::new();

    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) => {
            warn!(
                "env_agent: repos scan cannot read {} ({e}) — section will carry provenance only",
                root.display()
            );
            return section;
        }
    };

    let mut examined = 0usize;
    let mut budget_exceeded = false;
    for entry in entries.flatten() {
        examined += 1;
        if examined > REPO_SCAN_ENTRY_BUDGET {
            budget_exceeded = true;
            break;
        }
        let path = entry.path();
        // Cheap prefilter: most depth-1 entries under a workspace root are not
        // repositories at all (348 of 624 on the operator box), and this avoids
        // handing every one of them to libgit2.
        if !path.join(".git").exists() {
            continue;
        }
        match origin_of_checkout(&path) {
            Ok(Some(canonical)) => {
                let Some(key) = repo_key(&canonical) else {
                    warn!(
                        "env_agent: cannot derive a repo key from {canonical} — skipping this entry"
                    );
                    continue;
                };
                if !owner_allowlist.is_empty() && !owner_matches(&canonical, owner_allowlist) {
                    continue;
                }
                // Two entries can legitimately resolve to the same repository
                // (a checkout plus a differently-spelled second clone); they
                // normalize to the same key AND the same value, so last-write
                // is not a conflict.
                put(&mut section, &key, canonical);
            }
            Ok(None) => {}
            Err(reason) => warn!(
                "env_agent: skipping {} — {reason}",
                path.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| path.display().to_string())
            ),
        }
    }

    if budget_exceeded {
        warn!(
            "env_agent: repos scan stopped after {REPO_SCAN_ENTRY_BUDGET} entries under {} — \
             the section is INCOMPLETE; is the workspace root pointing somewhere unexpected?",
            root.display()
        );
    }

    section
}

/// Whether a canonical URL's owner segment is in the allowlist (case-insensitive
/// — forges treat owner names case-insensitively, and two boxes spelling one
/// owner differently must not read as different repositories).
fn owner_matches(canonical_url: &str, allowlist: &[String]) -> bool {
    let Some(path) = canonical_url
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('/'))
        .map(|(_, p)| p)
    else {
        return false;
    };
    let mut segments = path.rsplit('/');
    let _name = segments.next();
    let Some(owner) = segments.next() else {
        return false;
    };
    allowlist.iter().any(|a| a.eq_ignore_ascii_case(owner))
}

/// Collect the `repos` section: which repositories are cloned on this box, keyed
/// by identity and valued by the canonical clone URL, plus the provenance of the
/// root they were enumerated under.
///
/// Returns `None` only when the workspace root does not resolve — there is then
/// no observation to report, and publishing a bare provenance key saying
/// "unresolved" would assert a reading that was never taken. Everything else
/// returns `Some`, INCLUDING a resolved root under which nothing matched: that
/// is a real, comparable observation ("this box has none of the environment's
/// repos") and the section must carry it rather than vanish. `add_section`
/// drops empty sections, so the provenance key is also what keeps a
/// legitimately-empty result visible instead of silent.
pub fn collect_repos() -> Option<Section> {
    let resolved = workspace_root();
    if let Some(rejected) = resolved.rejected {
        warn!(
            "env_agent: repos capture — {} — continuing with the next resolution rung",
            rejected.describe()
        );
    }
    let kind = resolved.kind;
    let root = resolved.into_root()?;

    let allowlist = super::config::EnvAgentConfig::load()
        .map(|c| c.repo_owner_allowlist)
        .unwrap_or_default();

    let mut section = collect_repos_under(&root, &allowlist);
    // Written LAST and unconditionally: it is what makes an empty result a
    // stated observation rather than a dropped section.
    put(&mut section, REPOS_SCOPE_KEY, kind.wire());
    Some(section)
}

/// Route one probe outcome into the capture, and report whether it landed in the
/// unmeasured set. **Pure — unit-tested.**
///
/// The single writer of both halves, so they can never contradict each other: a
/// key lands in the section (Measured), in `unknown_keys` (TimedOut), or in
/// NEITHER (Failed — genuinely absent, and therefore still installable), and
/// never in both. Extracted so that invariant is testable synthetically, without
/// a box that happens to be slow enough to produce a timeout.
fn record_probe_outcome(
    section: &mut Section,
    unknown_keys: &mut BTreeSet<String>,
    key: &str,
    outcome: ProbeOutcome,
) -> bool {
    match outcome {
        ProbeOutcome::Measured(v) => {
            put(section, key, v);
            false
        }
        // Key still absent from the section — but recorded as UNMEASURED, not
        // as missing.
        ProbeOutcome::TimedOut => {
            unknown_keys.insert(key.to_string());
            true
        }
        // Genuinely not usable here: leave the key absent and say nothing — this
        // is the case the pull is SUPPOSED to classify as missing.
        ProbeOutcome::Failed => false,
    }
}

/// Consecutive captures in which a key came back unmeasured, keyed by section
/// key.
///
/// PROCESS-LOCAL and in-memory: no file, no schema, nothing to migrate or clean
/// up, and a runner restart simply starts counting again. That is the right
/// trade for its only job — turning a per-capture warn that reads identically on
/// its 1st and its 40th occurrence into a signal an operator can act on.
static UNKNOWN_STREAKS: std::sync::Mutex<BTreeMap<String, u32>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Count one more consecutive unmeasured capture for `key` and return the new
/// streak. A warn counter must never be able to take the capture loop down, so
/// it never panics.
///
/// **Poisoning is recovered from, not degraded to a constant.** A `Mutex` stays
/// poisoned for the PROCESS LIFETIME, so an `Err` arm that returned `1` did not
/// degrade one capture — it silently disabled the escalation permanently, and a
/// genuinely wedged probe would then warn in its "the box was busy" wording
/// forever. `into_inner` keeps the counter: the data behind it is a
/// `BTreeMap<String, u32>` that cannot be left in a broken invariant by a panic
/// between two of its own statements.
fn record_unknown_streak(key: &str) -> u32 {
    let mut streaks = UNKNOWN_STREAKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = streaks.entry(key.to_string()).or_insert(0);
    *entry = entry.saturating_add(1);
    *entry
}

/// Reset `key`'s streak — any DEFINITE outcome ends it, measured or failed.
/// Recovers from poisoning for the same reason [`record_unknown_streak`] does:
/// a streak that can never be CLEARED would eventually escalate every key.
fn clear_unknown_streak(key: &str) {
    UNKNOWN_STREAKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(key);
}

/// The warn text for one unmeasured key. **Pure — unit-tested.**
///
/// Past [`UNKNOWN_STREAK_ALARM`] it stops describing a busy box and starts
/// naming a wedged probe, because those are different operator actions: the
/// first resolves itself, the second never will, and a key that is unmeasured on
/// every pass of the capture loop is otherwise reported-and-never-acted-on
/// indefinitely with nothing to distinguish it from the transient case.
///
/// `interval_secs` is the loop's REAL interval (see
/// [`super::capture_interval_secs`]), passed in rather than assumed. This
/// message's entire job is telling an operator "this has been broken long enough
/// to act on", and it used to compute that from a hardcoded 15 minutes — wrong
/// twice over: the interval is configurable and floored at 60s (where it claimed
/// "~60 minutes" for ~3 minutes of elapsed time), and even at the default, N
/// captures span N-1 intervals, so four of them are 45 minutes and not 60.
fn unknown_streak_message(key: &str, streak: u32, interval_secs: u64) -> String {
    let head = format!(
        "env_agent: `{key} --version` exceeded both the {}s capture budget and the {}s confirming \
         retry — reporting it as UNMEASURED rather than missing, so `env apply` will not install \
         over a version it never read",
        CAPTURE_PROBE_BUDGET.as_secs(),
        CAPTURE_PROBE_RETRY_BUDGET.as_secs(),
    );
    if streak < UNKNOWN_STREAK_ALARM {
        format!("{head} (consecutive unmeasured captures: {streak})")
    } else {
        // N captures span N-1 intervals, at THIS runner's interval — not at a
        // hardcoded one.
        let elapsed_minutes = u64::from(streak.saturating_sub(1)) * interval_secs / 60;
        format!(
            "{head}. THIS KEY HAS NOW BEEN UNMEASURED FOR {streak} CONSECUTIVE CAPTURES \
             (~{elapsed_minutes} minutes, at this runner's {interval_secs}s capture interval): it \
             is a WEDGED probe, not a slow one, and it will not resolve on its own. `versions` \
             drift for `{key}` on this box is BLIND until it does — run `{key} --version` by hand \
             in the capture scope and fix or remove the shim. The runner will keep refusing to act \
             on the key in the meantime; it will NOT start treating it as absent, because \
             installing over a version nobody read is the failure this refusal exists to prevent."
        )
    }
}

/// The `package.json` this capture reports: **this repo's own**, at
/// `<workspace-root>/qontinui-runner/package.json`.
///
/// It resolves the runner's node package because that is what the `node_*` keys
/// have always described. The old form's doc claimed it preferred the
/// `qontinui-web` frontend manifest, but that branch was **unreachable**: the
/// walk started at `env!("CARGO_MANIFEST_DIR")` (`<root>/qontinui-runner/src-tauri`)
/// and probed `dir/package.json` FIRST on each iteration, so it hit
/// `<root>/qontinui-runner/package.json` on the second step and returned. Reading
/// the frontend manifest instead would silently retarget five keys
/// (`node_package_name`, `node_package_version`, `node_dep_*`) at a sibling repo,
/// leaving `node_package_name` describing a different package from the
/// `runner_crate_version` sitting beside it in the same section. Both must
/// describe THIS binary.
///
/// Anchored AT the resolved workspace root with **no upward walk**. The old form
/// walked up to 6 ancestors only because its origin was deep inside the
/// checkout; starting at the root, a climb can only leave the workspace and
/// report a stranger's `package.json` as this machine's — the same loose-anchor
/// class the plan's resolver predicate exists to kill (plan
/// `2026-08-04-remove-hardcoded-machine-paths-from-product-code`, slice 5
/// Phase 8).
fn workspace_package_json(workspace_root: &Path) -> Option<std::path::PathBuf> {
    let own = workspace_root.join(RUNNER_REPO_DIR).join("package.json");
    own.is_file().then_some(own)
}

/// The web-backend `pyproject.toml` under the resolved workspace root. `None`
/// when not present (e.g. a production machine without the source checkout) —
/// the key is then simply absent. Anchored, not walked; see
/// [`workspace_package_json`].
fn web_backend_pyproject(workspace_root: &Path) -> Option<std::path::PathBuf> {
    let candidate = workspace_root
        .join(WEB_REPO_DIR)
        .join("backend")
        .join("pyproject.toml");
    candidate.is_file().then_some(candidate)
}

/// Allowlisted env-var name prefixes. We keep ONLY names matching one of these;
/// the VALUE is structurally dropped (`"present"`). `DATABASE_URL` is an exact
/// name (no trailing prefix match) but listed here as a prefix so
/// `DATABASE_URL_REPLICA` etc. also match — still names only.
const ALLOWLIST_PREFIXES: &[&str] = &[
    "QONTINUI_",
    "COORD_",
    "REDIS_",
    "S3_",
    "MINIO_",
    "RUNNER_",
    "DATABASE_URL",
    "PG",
];

/// Collect the `env_contract` section: env var NAMES (allowlisted by prefix)
/// with value `"present"`. The VALUE is NEVER read — we iterate the names and
/// emit a constant, so a secret in `QONTINUI_SECRET_TOKEN` contributes only the
/// NAME, never the secret.
pub fn collect_env_contract() -> Section {
    let mut section = Section::new();
    for (name, _value) in std::env::vars() {
        if ALLOWLIST_PREFIXES.iter().any(|p| name.starts_with(p)) {
            // value DELIBERATELY discarded — names only.
            put(&mut section, &name, "present");
        }
    }
    section
}

// ============================================================================
// claude_accounts — SECRET-FREE roster topology
// ============================================================================
//
// Captures the machine's Claude Code account roster (which config dirs exist,
// the selection mode, and per-account credential/shortcut PRESENCE) so the
// backend can drift-check a machine's account wiring. This is a pure
// read + file-EXISTENCE-check collector: it never opens a credential file.
//
// CRATE-BOUNDARY NOTE: the roster module (`crate::claude_accounts`) lives in
// the BIN crate (declared in `main.rs`), so this LIB-crate collector cannot
// call it. We re-implement the tiny roster read inline against the same
// on-disk shape.

/// The wire spelling of the bin crate's `AccountSelectionMode::default()`
/// (settings.rs) — the mode a roster/settings file with no explicit field
/// resolves to. A string because this crate cannot name that enum; the bin
/// crate's `collector_default_spelling_matches_the_enum_default` test keeps
/// the two in step.
pub const DEFAULT_LOCAL_SELECTION_MODE: &str = "weighted_random";

/// On-disk probe of `claude-accounts.json` — only the fields this collector
/// needs. Selection mode is read as a raw string (snake_case on disk) to avoid
/// depending on the bin-crate `AccountSelectionMode` enum.
#[derive(serde::Deserialize, Default)]
struct AccountsFileProbe {
    #[serde(default)]
    claude_config_dirs: Vec<String>,
    #[serde(default)]
    account_selection_mode: Option<String>,
    #[serde(default)]
    claude_account_launch_commands: HashMap<String, String>,
}

/// On-disk probe of the fallback `settings.json`. SHAPE DIFFERS from
/// `claude-accounts.json`: the selection mode is NESTED at
/// `ai.claude_cli.account_selection_mode` (mirrors `claude_accounts.rs`'s
/// migration `SettingsProbe`). A flat lookup here silently yields the default —
/// a bug the settings-fallback test guards against.
#[derive(serde::Deserialize, Default)]
struct SettingsCliProbe {
    #[serde(default)]
    account_selection_mode: Option<String>,
}
#[derive(serde::Deserialize, Default)]
struct SettingsAiProbe {
    #[serde(default)]
    claude_cli: SettingsCliProbe,
}
#[derive(serde::Deserialize, Default)]
struct SettingsFileProbe {
    #[serde(default)]
    claude_config_dirs: Vec<String>,
    #[serde(default)]
    claude_account_launch_commands: HashMap<String, String>,
    #[serde(default)]
    ai: SettingsAiProbe,
}

/// Derive an account NAME from a config-dir path: the basename with a leading
/// `.claude-` prefix stripped (`.../.claude-gmail` → `gmail`). Splits on BOTH
/// separators so Windows (`\`) and POSIX (`/`) paths behave identically. When
/// the basename has no `.claude-` prefix, the basename is used as-is.
fn account_name(config_dir: &str) -> String {
    let base = config_dir
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(config_dir);
    base.strip_prefix(".claude-").unwrap_or(base).to_string()
}

/// Best-effort read of the user's shell profiles (PowerShell + `~/.bashrc`),
/// concatenated. Returns `None` when NONE are readable — the caller then omits
/// the `shortcut_*` keys entirely (fail-open: never error, never guess).
fn read_shell_profiles() -> Option<String> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(docs) = dirs::document_dir() {
        candidates.push(
            docs.join("WindowsPowerShell")
                .join("Microsoft.PowerShell_profile.ps1"),
        );
        candidates.push(
            docs.join("PowerShell")
                .join("Microsoft.PowerShell_profile.ps1"),
        );
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".bashrc"));
        candidates.push(home.join(".zshrc"));
    }
    let mut combined = String::new();
    for path in candidates {
        if let Ok(text) = std::fs::read_to_string(&path) {
            combined.push_str(&text);
            combined.push('\n');
        }
    }
    if combined.is_empty() {
        None
    } else {
        Some(combined)
    }
}

/// The bin crate's effective account-selection door: returns
/// `(effective_mode, source)` as wire strings — the mode from
/// `claude_accounts::effective_selection()` and its source
/// (`fleet` | `local` | `pinned`). Published as a FUNCTION (like
/// [`WorkspaceRootFn`] / [`PlansDirFn`]) because both halves move at runtime —
/// the fleet-policy poller refreshes the fleet term, the operator edits the
/// pin — so each capture must ask afresh.
///
/// The resolver lives in the BIN crate (see the CRATE-BOUNDARY NOTE above)
/// and reads the fleet-policy cache this lib crate cannot reach; re-deriving
/// it here would be a second rule for which mode governs.
pub type AccountSelectionFn = fn() -> (&'static str, &'static str);

static ACCOUNT_SELECTION_DOOR: std::sync::OnceLock<AccountSelectionFn> = std::sync::OnceLock::new();

/// Publish the runner's effective account-selection reader so
/// [`collect_claude_accounts`] can report the mode that actually governs and
/// its source. Called by the binary at boot next to [`publish_plans_dir`].
/// Idempotent — a second call is ignored.
///
/// Until it is published the section reports only `local_selection_mode`
/// and `selection_source=unknown` — never the file value under the
/// `selection_mode` key, which would claim a fleet-overridable value governs.
/// The door itself may also answer `unknown` as the source (the binary does
/// until coord's fleet-policy domain has answered in this process).
pub fn publish_account_selection(door: AccountSelectionFn) {
    let _ = ACCOUNT_SELECTION_DOOR.set(door);
}

/// `selection_source` value emitted before [`publish_account_selection`] has
/// run (or in a process that never publishes it).
const SELECTION_SOURCE_UNKNOWN: &str = "unknown";

/// Collect the `claude_accounts` section. Resolves the roster from
/// `dirs::config_dir()` and the user's shell profiles, asks the published
/// account-selection door (if any) for the effective mode and its source,
/// then delegates to the injectable core. Returns `None` when neither the
/// accounts file nor any config dir is found (so the isolation driver omits
/// the section).
pub fn collect_claude_accounts() -> Option<Section> {
    let config_root = dirs::config_dir()?;
    let profiles = read_shell_profiles();
    let effective = ACCOUNT_SELECTION_DOOR.get().map(|door| door());
    collect_claude_accounts_from(&config_root, profiles.as_deref(), effective)
}

/// Injectable core so tests can drive a temp config root (and control the
/// shell-profile text) without touching the real environment.
///
/// `effective` is the published door's answer — `(effective_mode, source)` —
/// passed in rather than read from the static so tests control it. Keys:
/// `local_selection_mode` is always the file value; with `Some` the section
/// also carries `selection_mode` (the EFFECTIVE mode) and `selection_source`
/// (`fleet` | `local` | `pinned`); with `None` it carries
/// `selection_source=unknown` and NO `selection_mode`.
///
/// SECRET-SAFETY INVARIANT (pinned by `secret_safety_claude_accounts_*`): this
/// function NEVER opens `.credentials.json` (or `.claude.json`) — it emits only
/// names/topology and `present`/`absent` flags. The one credential it reads is
/// an account's long-lived `CLAUDE_CODE_OAUTH_TOKEN` in `settings.json`, and
/// only through `claude_oauth_token::from_config_dir` to decide that flag; the
/// value never reaches the section.
fn collect_claude_accounts_from(
    config_root: &Path,
    profiles_text: Option<&str>,
    effective: Option<(&str, &str)>,
) -> Option<Section> {
    let runner_dir = config_root.join("com.qontinui.runner");
    let accounts_file = runner_dir.join("claude-accounts.json");
    let settings_file = runner_dir.join("settings.json");

    let mut config_dirs: Vec<String> = Vec::new();
    let mut local_selection_mode = String::from(DEFAULT_LOCAL_SELECTION_MODE);
    let mut launch_commands: HashMap<String, String> = HashMap::new();
    let mut accounts_file_found = false;

    // Primary source: claude-accounts.json (mode is top-level).
    if let Ok(contents) = std::fs::read_to_string(&accounts_file) {
        accounts_file_found = true;
        if let Ok(p) = serde_json::from_str::<AccountsFileProbe>(&contents) {
            config_dirs = p.claude_config_dirs;
            if let Some(m) = p.account_selection_mode.filter(|m| !m.is_empty()) {
                local_selection_mode = m;
            }
            launch_commands = p.claude_account_launch_commands;
        }
    } else if let Ok(contents) = std::fs::read_to_string(&settings_file) {
        // Fallback source: settings.json (mode is NESTED under ai.claude_cli).
        if let Ok(p) = serde_json::from_str::<SettingsFileProbe>(&contents) {
            config_dirs = p.claude_config_dirs;
            if let Some(m) =
                p.ai.claude_cli
                    .account_selection_mode
                    .filter(|m| !m.is_empty())
            {
                local_selection_mode = m;
            }
            launch_commands = p.claude_account_launch_commands;
        }
    }

    // Omit the section only when there is genuinely nothing to report.
    if !accounts_file_found && config_dirs.is_empty() {
        return None;
    }

    // (name, config_dir) pairs, sorted by name for stable output.
    let mut pairs: Vec<(String, String)> = config_dirs
        .iter()
        .map(|d| (account_name(d), d.clone()))
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut section = Section::new();
    match effective {
        Some((mode, source)) => {
            put(&mut section, "selection_mode", mode);
            put(&mut section, "selection_source", source);
        }
        None => put(&mut section, "selection_source", SELECTION_SOURCE_UNKNOWN),
    }
    put(&mut section, "local_selection_mode", local_selection_mode);
    let names: Vec<&str> = pairs.iter().map(|(n, _)| n.as_str()).collect();
    put(&mut section, "accounts", names.join(","));

    // auth_<name>: whether the account can log in — EXISTENCE of
    // <config_dir>/.credentials.json (NEVER opened), or a usable long-lived
    // `claude setup-token` token in its settings.json (the value is read only
    // to test its shape and is never emitted). An account holding only such a
    // token is logged in, so reporting it `absent` would be a false drift.
    for (name, dir) in &pairs {
        let creds = Path::new(dir).join(".credentials.json");
        let logged_in =
            creds.exists() || crate::claude_oauth_token::from_config_dir(Path::new(dir)).is_some();
        let flag = if logged_in { "present" } else { "absent" };
        put(&mut section, &format!("auth_{name}"), flag);
    }

    // shortcut_<name>: best-effort profile mention. FAIL-OPEN — when no profile
    // is readable we omit these keys rather than guessing `absent`.
    if let Some(text) = profiles_text {
        for (name, dir) in &pairs {
            let mentioned = text.contains(dir.as_str())
                || launch_commands
                    .get(dir)
                    .map(|c| !c.is_empty() && text.contains(c.as_str()))
                    .unwrap_or(false);
            let flag = if mentioned { "present" } else { "absent" };
            put(&mut section, &format!("shortcut_{name}"), flag);
        }
    }

    Some(section)
}

// ============================================================================
// harness section — the fleet's agent harness, as far as the filesystem shows
// ============================================================================
//
// Plan `2026-09-13-a-new-machine-cannot-discover-apply-or-verify-the-fleet-harness-config`
// Phase 3. A new machine configures itself through two unrelated layers, and
// only the product one (`versions` / `services` / `repos` …) was visible
// centrally. This section makes the OTHER layer — the `qontinui-claude-config`
// harness: the three workspace-root links, the installers' renders, the
// runner's `paths.plans_dir` and the plan-corpus invariant — a capture, so
// "every other fleet machine is UNKNOWN" becomes a drift query.
//
// **Report-only, by design (plan D3).** No apply module reads this section:
// replacing a real `<root>/plans` directory is destructive, and the
// consolidation plan required a blast-radius gate and a fold-in for exactly
// that act. Remediation stays a deliberate session.
//
// **File-observable state only — this NEVER shells out.** The capture loop runs
// every 60–900 s; the installers' `--check` arms take seconds each and need
// bash, so calling them here would park a blocking-pool worker on every tick
// for a reading the doctor already gives. The deep check is
// `qontinui-claude-config/scripts/capability-doctor.sh` (the plan's Phase 2);
// what this section publishes is the PER-MACHINE render each installer leaves
// on disk, which is what `--check` itself compares against — never the
// tracked source it copies from, which is identical on every clone and so can
// show no drift. Where an installer leaves no per-machine render at all (the
// Claude Code hooks half of `install-guard-hooks.sh`, whose settings.json is
// tracked and machine-independent) the key is named for what it measures
// (`root_settings_hooks`) rather than as `installer_*`. The one git question
// (`core.hooksPath`, linked worktrees) is answered from file reads that mirror
// `git rev-parse --git-path hooks` — see `git_hooks_dir`.
//
// **`plans_dir_relative` is root-RELATIVE, never the absolute path.** An
// absolute path differs on every box by construction (`C:\qontinui-root` vs
// `/home/…`), so publishing it would read as drift fleet-wide and pin the
// rollup at `warning` forever — the "drift signal rots" failure
// `devenv_drift.py` records for `repos`. The relative rendering is identical
// on every compliant box (`qontinui-dev-notes/plans`), so two machines with
// different roots compare `in_sync` on it. The absolute value stays readable
// locally through the Phase 2 doctor and the Paths settings page.
//
// Its full value set, so a reader of the wire does not have to infer it:
// a root-relative forward-slash path (`qontinui-dev-notes/plans` on a
// compliant box); `.` when the plans dir IS the workspace root, which would
// otherwise render as the empty string and read as `unset`; `unset` when the
// setting is absent or blank (the markdown-plan tier is OFF); `unread` when
// this process has no door to the setting (the one-shot CLI); and
// `outside-workspace` when it resolves somewhere else. A setting spelled
// relative is published normalized and verbatim — defensive only, since the
// setting is documented as absolute.
//
// **`harness_scope_kind` says which rung resolved the root.** Relative
// renderings make two roots comparable only when both were resolved as the
// same concept, so — like `repos_scope_kind` — the section publishes the
// resolution kind beside its readings. qontinui-web classifies it `derived`:
// reported, excluded from `in_sync`, never an apply line.

/// The provenance key: WHICH KIND of workspace-root resolution the harness
/// observations were taken under. The value is `WorkspaceRootKind::wire()`:
/// `declared` / `discovered` / `home_default` in practice. `session_repo_parent`
/// is in the enum but unreachable here, because the process-wide resolver
/// [`collect_harness`] uses passes no session repo; `unresolved` is in the enum
/// but never published, because an unresolved root yields no section at all. NOT
/// `ProbeScopeKind`, which is what `versions.probe_scope_kind` carries.
/// qontinui-web registers it as a derived key
/// (`devenv_section_policy._DERIVED_KEYS["harness"]`), so a pure provenance
/// difference never reads as drift; renaming it breaks that registration.
pub(crate) const HARNESS_SCOPE_KEY: &str = "harness_scope_kind";

/// The bin crate's `paths.plans_dir` door, published as a FUNCTION for the
/// same reason [`WorkspaceRootFn`] is: the setting is operator-editable and
/// re-read per call by every other consumer (the adapter's `PathReader`, the
/// session launcher, the plan-library door), so a capture must see the same
/// value they do on its next tick, never a boot-time snapshot.
///
/// The door is expected to run the setting through
/// `plan_workunit_adapter::resolve_plans_dir` (blank counts as unset) so this
/// section and the scan can never disagree about what "unset" means.
pub type PlansDirFn = fn() -> Option<String>;

static PLANS_DIR_DOOR: std::sync::OnceLock<PlansDirFn> = std::sync::OnceLock::new();

/// Publish the runner's `paths.plans_dir` reader so [`collect_harness`] can
/// render it. Called by the binary at boot next to
/// [`publish_workspace_root`]. Idempotent — a second call is ignored.
///
/// The setting lives behind the bin-crate settings facade, which this lib
/// crate provably cannot reach; until the door is published the section
/// reports the key as [`PLANS_DIR_UNREAD`] rather than guessing `unset`.
pub fn publish_plans_dir(door: PlansDirFn) {
    let _ = PLANS_DIR_DOOR.set(door);
}

/// The harness repo's checkout directory name under the workspace root.
const HARNESS_CONFIG_REPO_DIR: &str = "qontinui-claude-config";

/// The repo whose `plans/` directory is the fleet's ONE plan corpus
/// (`CLAUDE.md` → "Plan corpus authority"; operator instruction 2026-09-07).
const HARNESS_PLANS_REPO_DIR: &str = "qontinui-dev-notes";

/// `plans_dir_relative` when `paths.plans_dir` is absent or blank — the
/// markdown-plan tier is OFF on that box.
const PLANS_DIR_UNSET: &str = "unset";
/// `plans_dir_relative` when the setting is absolute and not under the
/// workspace root.
const PLANS_DIR_OUTSIDE: &str = "outside-workspace";
/// `plans_dir_relative` when this process has no door to the setting at all
/// (the standalone `qontinui_profile env capture` CLI, which has no settings
/// store). A statement of UNKNOWN, deliberately distinct from `unset`: the
/// runner-published capture is the ordinary one, and a one-shot CLI capture
/// that read `unset` here would assert a reading it never took.
const PLANS_DIR_UNREAD: &str = "unread";

/// What the settings door answered, or that there was no door.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlansDirReading {
    /// The door answered (already run through `resolve_plans_dir`, so `None`
    /// is "unset or blank").
    Read(Option<String>),
    /// No door published in this process.
    Unread,
}

/// One workspace-root entry's on-disk shape, read once by [`path_shape`] and
/// classified by the PURE [`link_state`] / [`invariant_class`] so every arm is
/// unit-testable over shapes a test box may not be able to create (a symlink
/// needs Developer Mode or elevation on Windows).
#[derive(Debug, Clone, PartialEq, Eq)]
enum PathShape {
    /// Nothing at that path.
    Missing,
    /// A symlink or junction. `resolved` is the FOLLOWED, canonical target
    /// (`None` when dangling); `raw_target` is the literal link text.
    Link {
        resolved: Option<PathBuf>,
        raw_target: PathBuf,
    },
    /// A regular directory.
    Dir,
    /// A regular file, with its contents when they were readable.
    File { contents: Option<String> },
    /// Stat'd, but as something none of the above (or the stat itself
    /// errored with something other than not-found).
    Unreadable,
}

/// Read `path`'s [`PathShape`] without following it. `symlink_metadata` on
/// purpose: a junction or symlink must be seen as itself. On Windows std's
/// `FileType::is_symlink` is true for both an NTFS symlink and a junction
/// (`IO_REPARSE_TAG_SYMLINK` / `IO_REPARSE_TAG_MOUNT_POINT` both carry the
/// name-surrogate bit), and `read_link` reads either — which is what lets a
/// no-elevation `mklink /J .claude …` (the README's Windows arm) read
/// `present` exactly like the `ln -s` form.
fn path_shape(path: &Path) -> PathShape {
    let md = match std::fs::symlink_metadata(path) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return PathShape::Missing,
        Err(_) => return PathShape::Unreadable,
    };
    let ft = md.file_type();
    if ft.is_symlink() {
        let raw_target = std::fs::read_link(path).unwrap_or_default();
        // `canonicalize` FOLLOWS the link; a dangling one errors.
        let resolved = std::fs::canonicalize(path).ok();
        return PathShape::Link {
            resolved,
            raw_target,
        };
    }
    if ft.is_dir() {
        return PathShape::Dir;
    }
    if ft.is_file() {
        return PathShape::File {
            contents: std::fs::read_to_string(path).ok(),
        };
    }
    PathShape::Unreadable
}

/// Whether two paths name the same place: canonical equality when both resolve,
/// else a lexical comparison of the normalized renderings (so a link whose
/// target is not on disk yet still compares against where it SHOULD point).
/// Case-insensitive on Windows, where the filesystem is.
fn same_place(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    let (na, nb) = (normalize_lexical(a), normalize_lexical(b));
    if cfg!(windows) {
        na.eq_ignore_ascii_case(&nb)
    } else {
        na == nb
    }
}

/// Forward-slash rendering with the Windows verbatim prefix and any trailing
/// separator stripped, for lexical comparison and for the published relative
/// path.
fn normalize_lexical(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let s = s.strip_prefix("//?/").unwrap_or(&s).to_string();
    s.trim_end_matches('/').to_string()
}

/// Fold `.` and `..` components out of a forward-slash rendering, so that a
/// prefix test can mean "descendant". **Pure — unit-tested.**
///
/// [`normalize_lexical`] deliberately does no folding and `render_under` is a
/// pure prefix test, so without this `<root>/../evil/plans` passes the prefix
/// test and publishes as `../evil/plans`: a path OUTSIDE the workspace root
/// wearing a root-relative spelling. Folding first answers the question the
/// prefix test is actually being asked. It also makes `<root>/./x` and
/// `<root>/x` ONE reading rather than two, which is what stops a `.` in one
/// operator's setting reading as drift against a peer box that spelled the
/// same directory plainly.
///
/// Purely lexical on purpose: it has to work on a path that does not exist
/// yet, which is the ordinary new-machine shape. A LEADING run of empty
/// components is preserved, so a UNC `//server/share` survives; an empty
/// component anywhere else (`<root>//x`, a doubled separator) is dropped, so
/// it folds to `<root>/x` instead of publishing as `/x` — a value that looks
/// absolute and reads as drift against a peer that spelled it plainly.
///
/// `..` is folded WITHOUT consulting the filesystem, so `<root>/link/../x`
/// reads as `<root>/x` even where the OS would resolve `..` after following
/// `link`. That is the declared-spelling reading this section publishes, by
/// the same choice (and with the same caveat) as [`plans_dir_relative`].
fn fold_lexical(p: &str) -> String {
    let mut it = p.split('/');
    let head = it.next().unwrap_or_default();
    let mut parts: Vec<&str> = Vec::new();
    let mut leading = true;
    for c in it {
        match c {
            "" if leading && head.is_empty() => parts.push(""),
            "" => {}
            "." => leading = false,
            ".." => {
                leading = false;
                parts.pop();
            }
            other => {
                leading = false;
                parts.push(other);
            }
        }
    }
    if parts.is_empty() {
        head.to_string()
    } else {
        format!("{head}/{}", parts.join("/"))
    }
}

/// Classify one harness link. **Pure over [`PathShape`] — unit-tested.**
///
/// - `present`: a link (symlink or junction) that RESOLVES to `expected`, or a
///   plain file whose contents `plain_file_ok` accepts — the README's two
///   non-link forms (`@qontinui-claude-config/CLAUDE.md`, and the
///   `dev-start.ps1` forwarding shim a box without elevation carries).
/// - `absent`: nothing at the path.
/// - `foreign`: something is there but it is not the harness's — a link
///   elsewhere, a dangling link (even one whose literal target is the right
///   relative path: the plan defines `present` as "present and resolving",
///   and the doctor and the bootstrap both read a dangling link as broken —
///   a session at that root loads nothing through it), a real directory, a
///   file with other contents.
/// - `unknown`: the path could not be stat'd or read; not asserted either way.
///
/// The literal link text (`raw_target`) is never consulted for the verdict;
/// the collector logs it beside a dangling link so the intent stays readable.
fn link_state(shape: &PathShape, expected: &Path, plain_file_ok: fn(&str) -> bool) -> &'static str {
    match shape {
        PathShape::Missing => "absent",
        PathShape::Unreadable => "unknown",
        PathShape::Dir => "foreign",
        PathShape::File { contents: None } => "unknown",
        PathShape::File {
            contents: Some(text),
        } => {
            if plain_file_ok(text) {
                "present"
            } else {
                "foreign"
            }
        }
        // Dangling: nothing is served through it, whatever it was meant to
        // point at. Same reading as `invariant_class`'s dangling arm.
        PathShape::Link { resolved: None, .. } => "foreign",
        PathShape::Link {
            resolved: Some(target),
            ..
        } => {
            if same_place(target, expected) {
                "present"
            } else {
                "foreign"
            }
        }
    }
}

/// A plain-file `CLAUDE.md` is the harness's when its ONLY non-blank line is
/// the Claude Code include of the served one.
fn claude_md_plain_ok(text: &str) -> bool {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    matches!(
        (lines.next(), lines.next()),
        (Some("@qontinui-claude-config/CLAUDE.md"), None)
    )
}

/// A plain-file `dev-start.ps1` is the harness's when some line of it is the
/// README's forwarding shim: first non-blank character `&` (PowerShell's call
/// operator), then an opening quote, and the tracked script's path on that
/// same line (either separator spelling). The same predicate the capability
/// doctor's `harness_links` row greps for
/// (`^[[:space:]]*&[[:space:]]*["'].*qontinui-claude-config[\/]scripts[\/]dev-start\.ps1`),
/// so the two never disagree about a shim. A file that merely MENTIONS the
/// path — a comment, a copy of the real script that names itself — is not a
/// forwarder and reads `foreign`.
fn dev_start_plain_ok(text: &str) -> bool {
    text.lines().any(|line| {
        let Some(rest) = line.trim_start().strip_prefix('&') else {
            return false;
        };
        let rest = rest.trim_start();
        if !(rest.starts_with('"') || rest.starts_with('\'')) {
            return false;
        }
        rest.contains("qontinui-claude-config\\scripts\\dev-start.ps1")
            || rest.contains("qontinui-claude-config/scripts/dev-start.ps1")
    })
}

/// `.claude` has no plain-file form: the umbrella link is load-bearing (the
/// guard hooks find `cargo-guard.sh` by traversing through it).
fn never_plain_ok(_: &str) -> bool {
    false
}

/// Classify the plan-corpus invariant (consolidation plan Design decision 2:
/// "at most one writable plan corpus per machine"). **Pure — unit-tested.**
///
/// - `(a)`: no `<root>/plans` at all.
/// - `(b)`: `<root>/plans` is a link resolving to the tracked corpus.
/// - `(c)`: `<root>/plans` is a second writable corpus — a real directory, or
///   a link to somewhere OTHER than the tracked corpus. Report only (D3).
/// - `unknown`: the path is there but the probe could not settle it (dangling
///   link, a plain file, an unreadable entry).
fn invariant_class(shape: &PathShape, tracked: &Path) -> &'static str {
    match shape {
        PathShape::Missing => "(a)",
        PathShape::Dir => "(c)",
        PathShape::Link {
            resolved: Some(r), ..
        } => {
            if same_place(r, tracked) {
                "(b)"
            } else {
                "(c)"
            }
        }
        // Dangling: nothing writable behind it, but not (a) either — say so
        // rather than pick. The raw target is deliberately not consulted: a
        // link whose target does not exist cannot be a corpus.
        PathShape::Link { resolved: None, .. } => "unknown",
        PathShape::File { .. } | PathShape::Unreadable => "unknown",
    }
}

/// Render `paths.plans_dir` relative to the workspace root. **Pure —
/// unit-tested.** See the section header for why the absolute path is never
/// published.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn plans_dir_relative(root: &Path, reading: &PlansDirReading) -> String {
    let configured = match reading {
        PlansDirReading::Unread => return PLANS_DIR_UNREAD.to_string(),
        PlansDirReading::Read(None) => return PLANS_DIR_UNSET.to_string(),
        PlansDirReading::Read(Some(p)) => Path::new(p),
    };
    if !is_absolute_any_platform(configured) {
        // Already a relative rendering; publish it normalized. The setting is
        // documented as absolute, so this arm is defensive rather than a
        // supported spelling.
        let rel = normalize_lexical(configured);
        return rel.trim_start_matches("./").to_string();
    }
    let same = |a: &str, b: &str| {
        if cfg!(windows) {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    // Render `cfg_n` against one spelling of the root: the relative path when
    // it is under it, `.` for the root itself, `None` otherwise.
    let render_under = |root_n: &str, cfg_n: &str| -> Option<String> {
        let prefix = format!("{root_n}/");
        let under = cfg_n
            .get(..prefix.len())
            .map(|head| same(head, &prefix))
            .unwrap_or(false);
        if under {
            Some(cfg_n[prefix.len()..].to_string())
        } else if same(cfg_n, root_n) {
            // The root itself as the plans dir: the relative rendering would
            // be empty, which reads as unset. Name it.
            Some(".".to_string())
        } else {
            None
        }
    };
    let root_lex = fold_lexical(&normalize_lexical(root));
    let root_canon = std::fs::canonicalize(root)
        .ok()
        .map(|r| normalize_lexical(&r));

    // THE DECLARED SPELLING FIRST, against both spellings of the root. This
    // ordering is the whole correctness of this function, and it is the same
    // lesson the Phase 2 doctor learned the hard way (plan §4 Phase 2
    // "Post-land" defect 2): compare what the operator WROTE before resolving
    // anything, because resolution answers a different question.
    //
    // Canonical-first published a value that MOVED while the setting stood
    // still. `canonicalize` follows every component, so wherever any
    // intermediate component is a link — `<root>/qontinui-dev-notes` a
    // junction, inside the root or out of it — the reading flipped the moment
    // somebody created the leaf directory: `qontinui-dev-notes/plans` while it
    // did not exist (no canonical form, so the lexical arm answered), and
    // `notes-checkout/plans` or `outside-workspace` once it did. Two boxes
    // then differ on a key neither operator touched, which is the "drift
    // signal rots" failure this section is built to avoid.
    let declared = fold_lexical(&normalize_lexical(configured));
    let by_declared = render_under(&root_lex, &declared).or_else(|| {
        root_canon
            .as_deref()
            .and_then(|rc| render_under(rc, &declared))
    });

    match std::fs::canonicalize(configured) {
        // The declared spelling did not land under the root, but the path
        // exists — so resolve it and try again. This is the arm that stops a
        // `subst` alias or a case difference from faking an `outside-workspace`
        // for a path the operator spelled through a THIRD alias of the root,
        // one that is neither the configured root nor its canonical form.
        //
        // When the declared and canonical renderings differ ONLY by ASCII case
        // (a Windows setting typed `D:/Root/Qontinui-Dev-Notes/plans`), the
        // canonical one — the case on disk — is published, so two boxes
        // pointing at the same directory do not read as drift over how an
        // operator capitalised it. A link, which renders a different NAME,
        // still publishes the declared spelling. Windows only: on a
        // case-sensitive filesystem a case-only difference is a different
        // NAME (a link `Notes` -> `notes`), which declared-first keeps.
        Ok(c) => {
            let cfg_n = normalize_lexical(&c);
            let by_canonical = render_under(root_canon.as_deref().unwrap_or(&root_lex), &cfg_n);
            match (by_declared, by_canonical) {
                (Some(d), Some(canon)) if cfg!(windows) && d.eq_ignore_ascii_case(&canon) => canon,
                (Some(d), _) => d,
                (None, Some(canon)) => canon,
                (None, None) => PLANS_DIR_OUTSIDE.to_string(),
            }
        }
        // The configured directory does not exist (yet), so it has no
        // canonical form and the declared spelling is all there is. The honest
        // caveat: a not-yet-existing path spelled through a third alias of the
        // root reads `outside-workspace` here although it would resolve inside
        // once created. Chosen over publishing `unknown` because a plans dir
        // that does not exist is, for the scan, a dir with no plans in it
        // either way — the reading a peer box compares against is where the
        // operator POINTED it, and two spellings cover every way this fleet's
        // boxes actually spell their roots.
        Err(_) => by_declared.unwrap_or_else(|| PLANS_DIR_OUTSIDE.to_string()),
    }
}

/// `Path::is_absolute` is platform-bound: on Windows `/foo` and `\foo` are
/// "root-anchored but drive-relative" and read as NOT absolute, so a
/// POSIX-spelled setting (a WSL path, a setting copied from a Linux box)
/// would be published VERBATIM as if it were a relative rendering. Anything
/// beginning with a separator is absolute for this section's purpose on every
/// platform: it is never a path under the workspace root.
fn is_absolute_any_platform(p: &Path) -> bool {
    if p.is_absolute() {
        return true;
    }
    let s = p.to_string_lossy();
    s.starts_with('/') || s.starts_with('\\')
}

/// `present` / `absent` for a plain existence probe.
fn presence(exists: bool) -> &'static str {
    if exists {
        "present"
    } else {
        "absent"
    }
}

/// `root_settings_hooks`: the `settings.json` a Claude Code session rooted at
/// the workspace root actually loads — `<root>/.claude/settings.json`, read
/// THROUGH whatever `.claude` is at the root — declares a non-empty `hooks`
/// object.
///
/// **Why this is not `installer_guard_hooks`.** `install-guard-hooks.sh`'s
/// Claude-Code-hooks half leaves NO per-machine render: since 2026-08-16 the
/// manifest addresses every hook as `${CLAUDE_PROJECT_DIR}/…`, expanded by
/// the harness at invocation time, so the `settings.json` it merges into is
/// the config repo's TRACKED one and is byte-identical and correct on every
/// checkout (`hooks.json` `_workspace_root`). Reading it as "installer state"
/// therefore read `present` on every fresh clone and could never show drift.
/// The installer's only per-machine output is its `_git_hooks` half, which
/// `installer_git_hooks` covers. What CAN differ per box is which tree the
/// root's `.claude` serves — absent, a foreign link, a stale copied
/// directory — and that is what this key measures: it is the same file
/// `install-guard-hooks.sh --check` reads (`$ROOT/.claude/settings.json`).
fn root_settings_hooks(root: &Path) -> bool {
    let path = root.join(".claude").join("settings.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    v.get("hooks")
        .and_then(Value::as_object)
        .map(|h| !h.is_empty())
        .unwrap_or(false)
}

/// Skill directory names under `<config repo>/.agents/skills` the installer
/// enumerates: real directories whose name does not start with `_` or `.`
/// (`install-agent-skills.ps1`: "not skills, matching the convention the
/// command files and .claude/skills/ already use for shared assets").
fn agent_skill_sources(config_repo: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(config_repo.join(".agents").join("skills")) else {
        return Vec::new();
    };
    rd.flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            !(name.starts_with('_') || name.starts_with('.'))
        })
        .map(|e| e.path())
        .collect()
}

/// The agent-skills installer's render. `install-agent-skills.ps1` installs
/// INTO the user level — `~/.agents/skills/<name>` (its default
/// `-Destination` is `$env:USERPROFILE\.agents\skills`), one junction per
/// skill pointing at `<config repo>/.agents/skills/<name>` — because project
/// `.agents` discovery stops at the git repo root and a session inside
/// `qontinui-coord` never sees a workspace-root copy. The repo directory is
/// the SOURCE it copies from, tracked on every clone, so probing it read
/// `present` everywhere and measured nothing.
///
/// `present` when at least one skill the repo source enumerates is wired at
/// the install root the way `-Check` accepts it: a link at
/// `<home>/.agents/skills/<name>` resolving to that source directory. A real
/// directory there is what `-Check` calls MISPOINTED and does not count; a
/// link to another checkout's copy does not count either (that is the drift
/// this key exists to show). No home dir, or no source to compare against,
/// is `absent` — the installer itself refuses to report green on an empty
/// source enumeration.
fn agent_skills_installed(config_repo: &Path, home: Option<&Path>) -> bool {
    let Some(home) = home else {
        return false;
    };
    let install_root = home.join(".agents").join("skills");
    agent_skill_sources(config_repo).into_iter().any(|src| {
        let Some(name) = src.file_name() else {
            return false;
        };
        match path_shape(&install_root.join(name)) {
            PathShape::Link {
                resolved: Some(target),
                ..
            } => same_place(&target, &src),
            _ => false,
        }
    })
}

/// The directory git runs hooks out of for the checkout at `repo`, resolved
/// with `git rev-parse --git-path hooks` semantics from FILE READS ONLY — the
/// capture loop never shells out (section header). `install-guard-hooks.sh`
/// asks git itself; this mirrors the answer for the shapes on this fleet:
///
/// 1. `<repo>/.git` is a directory (a primary checkout) → that is the git
///    dir; a FILE (a linked worktree) holds `gitdir: <path>`, relative to the
///    repo dir when relative.
/// 2. A linked worktree's git dir carries a `commondir` file naming the MAIN
///    repository's `.git` (relative to the git dir when relative); hooks live
///    under the COMMON dir, which is why one install covers a repo and every
///    worktree off it.
/// 3. `core.hooksPath` overrides the whole thing. Read from the repo's own
///    config (`<common>/config`, plus `<gitdir>/config.worktree` when
///    `extensions.worktreeConfig` is on) and then the user's global config
///    (`~/.gitconfig`, `$XDG_CONFIG_HOME/git/config` or `~/.config/git/config`),
///    local winning over global as git's precedence has it. A relative
///    `hooksPath` is relative to the worktree top level; `~/` expands to the
///    home dir. The SYSTEM config (`/etc/gitconfig`, the Git-for-Windows
///    install's) is not read: a `core.hooksPath` there is not a shape this
///    fleet has, and a wrong-but-honest miss here shows as `absent`, which
///    the doctor's live `git rev-parse` then corrects.
///
/// `None` when `<repo>/.git` is neither a dir nor a parseable gitdir file.
fn git_hooks_dir(repo: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let (git_dir, common_dir) = git_dir_and_common_dir(repo)?;
    git_hooks_dir_from(repo, &git_dir, &common_dir, home)
}

/// `<repo>`'s git dir and git COMMON dir, read from disk the way git does:
/// `.git` as a directory, or a `gitdir:` file (a linked worktree) whose git
/// dir may carry a `commondir` pointer. `None` when `<repo>/.git` is neither.
fn git_dir_and_common_dir(repo: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = repo.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let target = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("gitdir:"))?
            .trim();
        if target.is_empty() {
            return None;
        }
        let target = Path::new(target);
        if target.is_absolute() {
            target.to_path_buf()
        } else {
            repo.join(target)
        }
    };
    let common_dir = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => {
            let t = text.trim();
            if t.is_empty() {
                git_dir.clone()
            } else if Path::new(t).is_absolute() {
                PathBuf::from(t)
            } else {
                git_dir.join(t)
            }
        }
        Err(_) => git_dir.clone(),
    };
    Some((git_dir, common_dir))
}

/// The body of [`git_hooks_dir`] once the two git dirs are known.
fn git_hooks_dir_from(
    repo: &Path,
    git_dir: &Path,
    common_dir: &Path,
    home: Option<&Path>,
) -> Option<PathBuf> {
    // core.hooksPath, most specific source first.
    let mut hooks_path: Option<String> = None;
    let local_cfg = std::fs::read_to_string(common_dir.join("config")).unwrap_or_default();
    if git_config_bool(&local_cfg, "extensions", "worktreeconfig") {
        let wt_cfg = std::fs::read_to_string(git_dir.join("config.worktree")).unwrap_or_default();
        hooks_path = git_config_value(&wt_cfg, "core", "hookspath");
    }
    if hooks_path.is_none() {
        hooks_path = git_config_value(&local_cfg, "core", "hookspath");
    }
    if hooks_path.is_none() {
        if let Some(home) = home {
            let xdg = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| home.join(".config"));
            for global in [home.join(".gitconfig"), xdg.join("git").join("config")] {
                if let Ok(text) = std::fs::read_to_string(&global) {
                    hooks_path = git_config_value(&text, "core", "hookspath");
                    if hooks_path.is_some() {
                        break;
                    }
                }
            }
        }
    }

    Some(match hooks_path {
        Some(hp) => {
            let hp = match (hp.strip_prefix("~/"), home) {
                (Some(rest), Some(home)) => home.join(rest),
                _ => PathBuf::from(&hp),
            };
            if hp.is_absolute() {
                hp
            } else {
                repo.join(hp)
            }
        }
        None => common_dir.join("hooks"),
    })
}

/// The last `<section>.<key> = value` in a git config text, keys compared
/// case-insensitively as git does (section and key names are; subsections are
/// not, and none is asked for here). Minimal on purpose: `[section]` headers,
/// `key = value` lines, `#`/`;` comment lines, surrounding quotes stripped.
/// Includes (`[include] path = …`) are not followed — a `core.hooksPath`
/// reached only through one reads as absent, same honest miss as the system
/// config in [`git_hooks_dir`].
fn git_config_value(text: &str, section: &str, key: &str) -> Option<String> {
    let mut in_section = false;
    let mut found = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            let header = header.split(']').next().unwrap_or("").trim();
            // `[core]` matches; `[core "sub"]` is a subsection and does not.
            in_section = header.eq_ignore_ascii_case(section);
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case(key) {
            continue;
        }
        let v = v.trim();
        let v = v
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(v);
        found = Some(v.to_string());
    }
    found
}

/// A git config boolean (`true` / `yes` / `on` / `1`, case-insensitive).
fn git_config_bool(text: &str, section: &str, key: &str) -> bool {
    git_config_value(text, section, key)
        .map(|v| {
            let v = v.to_ascii_lowercase();
            v == "true" || v == "yes" || v == "on" || v == "1"
        })
        .unwrap_or(false)
}

/// The accounts installer's render: the runner's machine-global roster
/// (`<config dir>/com.qontinui.runner/claude-accounts.json` — the PRIMARY
/// source [`collect_claude_accounts_from`] reads, through the same probe)
/// naming at least one per-account config dir that exists on disk.
///
/// **Only the primary source, and that is the intended reading.** That
/// collector also has a `settings.json` FALLBACK (accounts nested under
/// `ai.claude_cli`); this key does not, because the roster file IS the
/// installer's render and a box configured only through the fallback has not
/// run the installer. So `installer_claude_accounts: absent` beside a
/// populated `claude_accounts` section is a true reading of two different
/// questions, not a contradiction — stated here because the two sections sit
/// in one envelope and the disagreement is otherwise unexplained. The `.claude-<id>`
/// dirs themselves live under the installer's accounts root (not under the
/// runner's config dir), which is why the roster is the anchor rather than a
/// directory enumeration.
fn claude_accounts_installed(config_root: Option<&Path>) -> bool {
    let Some(config_root) = config_root else {
        return false;
    };
    let roster = config_root
        .join("com.qontinui.runner")
        .join("claude-accounts.json");
    let Ok(text) = std::fs::read_to_string(&roster) else {
        return false;
    };
    let Ok(probe) = serde_json::from_str::<AccountsFileProbe>(&text) else {
        return false;
    };
    probe
        .claude_config_dirs
        .iter()
        .any(|d| !d.trim().is_empty() && Path::new(d).is_dir())
}

/// On-disk probe of `scripts/repo-git-hooks.json` — only the fields this
/// collector needs. The roster is the installer's own DATA file: its control
/// flow names no repo, so "which repos should be armed here" is this file and
/// nothing else, and reading it keeps the capture from carrying a second copy
/// of the list that could drift from the installer's.
#[derive(serde::Deserialize, Default)]
struct RepoGitHooksProbe {
    #[serde(default)]
    hooks: Vec<RepoGitHookRow>,
}

/// One `(repo, hook_type)` row of the roster. `repo` is a directory name
/// under the workspace root; `hook_type` is the git hook the installer arms
/// (`pre-push` today).
#[derive(serde::Deserialize)]
struct RepoGitHookRow {
    repo: String,
    hook_type: String,
}

/// `install-repo-git-hooks.sh`'s render: for every `(repo, hook_type)` the
/// roster declares, a hook file at the place git would actually run it from.
///
/// The fourth installer with a per-machine render, and the one whose absence
/// is least visible: the component's own manifest records that
/// `qontinui-runner`'s pre-push cargo gate — a 60–90 s local mirror of CI's
/// Rust gate — was, measured 2026-08-26, *"installed NOWHERE … A capability
/// available to nobody"*. That is exactly the fleet-wide invisibility this
/// section exists to end, and the capability doctor already carries the same
/// question as its `installer_repo_git_hooks` row (Phase 2), so publishing it
/// keeps the local and central readings of the harness the same shape.
///
/// A row is armed only on the installer's OWN reading of the file, applied
/// here as plain file reads (section header: never shells out):
///
/// - the hook file carries one of the two marks the installer's classifier
///   accepts — its shim mark ([`REPO_HOOKS_SHIM_MARK`]) or pre-commit's
///   generated header (`generated by pre-commit` / `hook-impl`, ASCII case-
///   insensitive). Any other file at that path is the installer's
///   `UNMANAGED`, which its `--check` fails, so it must not read `present`;
/// - the hooks dir sits inside the repo's git COMMON dir. A `core.hooksPath`
///   pointing elsewhere (a global hooks dir, a tracked `.githooks`) is the
///   installer's `SKIPPED`, also a failure;
/// - on Unix, the file is executable — git silently ignores a hook that is not.
///
/// Whether an armed stage has DRIFTED from the pre-commit config stays the
/// doctor's `--check` question and deliberately not this loop's.
///
/// `present` only when the roster is non-empty AND every row is armed: a
/// partially armed roster is not armed, and an empty or unreadable roster is
/// `absent` rather than a vacuous green — the same fail-closed rule
/// [`agent_skills_installed`] applies to its own source enumeration.
fn repo_git_hooks_installed(root: &Path, config_repo: &Path, home: Option<&Path>) -> bool {
    let roster = config_repo.join("scripts").join("repo-git-hooks.json");
    let Ok(text) = std::fs::read_to_string(&roster) else {
        return false;
    };
    let probe = match serde_json::from_str::<RepoGitHooksProbe>(&text) {
        Ok(p) => p,
        Err(e) => {
            // Fail closed, but SAY so. Serde rejects the whole document when
            // any row is malformed, so one bad row makes this key `absent`
            // fleet-wide even where every other row is armed — and without a
            // line here that is indistinguishable from "this box has no config
            // repo", which is the ordinary benign reading.
            warn!(
                "env_agent: harness capture — {} is unparseable ({e}); reporting installer_repo_git_hooks=absent",
                roster.display()
            );
            return false;
        }
    };
    if probe.hooks.is_empty() {
        return false;
    }
    probe.hooks.iter().all(|row| {
        let name = row.repo.trim();
        let hook = row.hook_type.trim();
        // The roster declares a checkout DIRECTORY NAME under the workspace
        // root and a git hook name. Anything with a separator, a `.`/`..`
        // component, or an absolute spelling is not that, and joining it would
        // silently probe somewhere else entirely — so the row fails closed
        // instead of making the doc comment above a wish.
        let plain = |v: &str| {
            !v.is_empty()
                && !v.contains('/')
                && !v.contains('\\')
                && !v.contains(':')
                && v != "."
                && v != ".."
                && !is_absolute_any_platform(Path::new(v))
        };
        if !plain(name) || !plain(hook) {
            warn!(
                "env_agent: harness capture — {} declares a row this collector will not probe (repo={:?} hook_type={:?}); reporting installer_repo_git_hooks=absent",
                roster.display(),
                row.repo,
                row.hook_type
            );
            return false;
        }
        // A repo this box has not cloned resolves no hooks dir, which reads
        // `absent` — a stated observation, not an error.
        repo_hook_is_armed(&root.join(name), hook, home)
    })
}

/// `install-repo-git-hooks.sh`'s `SHIM_MARK`: the line its generated shim
/// carries, and the first of the two marks its classifier treats as managed.
const REPO_HOOKS_SHIM_MARK: &str = "# qontinui-repo-git-hooks managed shim";

/// One roster row's verdict — see [`repo_git_hooks_installed`].
fn repo_hook_is_armed(repo: &Path, hook: &str, home: Option<&Path>) -> bool {
    let Some((git_dir, common_dir)) = git_dir_and_common_dir(repo) else {
        return false;
    };
    let Some(hooks_dir) = git_hooks_dir_from(repo, &git_dir, &common_dir, home) else {
        return false;
    };
    // Containment, compared lexically on the folded forward-slash spelling the
    // rest of this section uses, so a `..` in a `commondir` pointer or a
    // hooksPath cannot fake (or hide) a descendant.
    let common = fold_lexical(&normalize_lexical(&common_dir));
    let hooks = fold_lexical(&normalize_lexical(&hooks_dir));
    if !hooks.starts_with(&format!("{common}/")) {
        return false;
    }
    let file = hooks_dir.join(hook);
    let Ok(text) = std::fs::read_to_string(&file) else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    let managed = text.contains(REPO_HOOKS_SHIM_MARK)
        || lower.contains("generated by pre-commit")
        || lower.contains("hook-impl");
    managed && hook_file_is_executable(&file)
}

/// Git runs a hook only when it is executable. Windows has no execute bit, and
/// Git for Windows runs any file at the path, so there it is always `true`.
#[cfg(unix)]
fn hook_file_is_executable(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(file)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn hook_file_is_executable(_file: &Path) -> bool {
    true
}

/// One workspace-root link to judge: the section key, the entry name under
/// the root, where the README says it points, and which plain-file contents
/// (if any) count as the harness's.
type HarnessLinkSpec = (&'static str, &'static str, PathBuf, fn(&str) -> bool);

/// Collect the `harness` section: the fleet harness's file-observable state
/// under the workspace root. See the section header.
///
/// Returns `None` only when the workspace root does not resolve — no
/// observation, no section, exactly as [`collect_repos`]. A resolved root
/// under which nothing is installed still returns `Some` (every key `absent`,
/// the invariant `(a)`): that is a real, comparable observation — "this box
/// has no harness" — and the one this section exists to make visible.
pub fn collect_harness() -> Option<Section> {
    let resolved = workspace_root();
    if let Some(rejected) = resolved.rejected {
        warn!(
            "env_agent: harness capture — {} — continuing with the next resolution rung",
            rejected.describe()
        );
    }
    let kind = resolved.kind;
    let root = resolved.into_root()?;
    let plans_dir = match PLANS_DIR_DOOR.get() {
        Some(door) => PlansDirReading::Read(door()),
        None => PlansDirReading::Unread,
    };
    let config_root = dirs::config_dir();
    let home = dirs::home_dir();
    Some(collect_harness_under(
        &root,
        &plans_dir,
        config_root.as_deref(),
        home.as_deref(),
        kind,
    ))
}

/// Injectable core of [`collect_harness`]: `root` is the workspace root,
/// `plans_dir` the settings door's answer, `config_root` the platform config
/// dir the accounts roster lives under, `home` the user's home dir (the
/// agent-skills install root and the global git config live under it), `kind`
/// the rung that resolved `root` — published as [`HARNESS_SCOPE_KEY`]. Every
/// value is a `Value::String`.
fn collect_harness_under(
    root: &Path,
    plans_dir: &PlansDirReading,
    config_root: Option<&Path>,
    home: Option<&Path>,
    kind: qontinui_types::paths::WorkspaceRootKind,
) -> Section {
    let config_repo = root.join(HARNESS_CONFIG_REPO_DIR);
    let mut section = Section::new();

    // The three workspace-root links, each judged against where the README
    // says it points.
    let links: [HarnessLinkSpec; 3] = [
        (
            "link_claude_dir",
            ".claude",
            config_repo.join(".claude"),
            never_plain_ok,
        ),
        (
            "link_claude_md",
            "CLAUDE.md",
            config_repo.join("CLAUDE.md"),
            claude_md_plain_ok,
        ),
        (
            "link_dev_start",
            "dev-start.ps1",
            config_repo.join("scripts").join("dev-start.ps1"),
            dev_start_plain_ok,
        ),
    ];
    for (key, name, expected, plain_ok) in links {
        let link = root.join(name);
        let shape = path_shape(&link);
        if let PathShape::Link {
            resolved: None,
            raw_target,
        } = &shape
        {
            // The verdict is `foreign` (nothing is served through it); the
            // literal target is the one thing that says what was intended.
            warn!(
                "env_agent: harness capture — {} is a dangling link (literal target {}); a session at this root loads nothing through it",
                link.display(),
                raw_target.display()
            );
        }
        put(&mut section, key, link_state(&shape, &expected, plain_ok));
    }

    // The harness repo itself — a `.git` dir (canonical checkout) or file
    // (linked worktree) both count as "cloned".
    let git_marker = config_repo.join(".git");
    put(&mut section, "config_repo", presence(git_marker.exists()));

    // What the root's `.claude` actually serves (see `root_settings_hooks`
    // for why this is not an `installer_*` key).
    put(
        &mut section,
        "root_settings_hooks",
        presence(root_settings_hooks(root)),
    );

    // Installer renders — the per-machine state each installer leaves,
    // file-observable only, never `--check`. Never tracked source: a key that
    // reads the clone reads `present` on every box and can show no drift.
    put(
        &mut section,
        "installer_agent_skills",
        presence(agent_skills_installed(&config_repo, home)),
    );
    put(
        &mut section,
        "installer_claude_accounts",
        presence(claude_accounts_installed(config_root)),
    );
    // The `_git_hooks` half of install-guard-hooks.sh: the trailer hook in the
    // hooks dir git would actually run it from (`core.hooksPath`, linked
    // worktrees), resolved by `git_hooks_dir` without shelling out. Scoped to
    // the CONFIG REPO's hooks dir: that installer reaches more than one
    // checkout, and this key answers "is the trailer hook armed where the
    // harness lives", not "is it armed everywhere".
    put(
        &mut section,
        "installer_git_hooks",
        presence(
            git_hooks_dir(&config_repo, home)
                .map(|d| d.join("prepare-commit-msg").is_file())
                .unwrap_or(false),
        ),
    );

    // `install-repo-git-hooks.sh`'s render: every `(repo, hook_type)` its
    // roster declares, armed at the path git runs hooks from. Resolved with
    // the same `git_hooks_dir` the key above uses, so `core.hooksPath` and a
    // linked worktree are honoured here too.
    put(
        &mut section,
        "installer_repo_git_hooks",
        presence(repo_git_hooks_installed(root, &config_repo, home)),
    );

    // The runner's plans dir, root-relative.
    put(
        &mut section,
        "plans_dir_relative",
        plans_dir_relative(root, plans_dir),
    );

    // The plan-corpus invariant.
    let plans_link = root.join("plans");
    let tracked = root.join(HARNESS_PLANS_REPO_DIR).join("plans");
    let shape = path_shape(&plans_link);
    put(
        &mut section,
        "invariant_class",
        invariant_class(&shape, &tracked),
    );
    // Every key above is a probe under `root` or a rendering relative to it,
    // so the section carries WHICH rung resolved that root — exactly as
    // `repos` does with `REPOS_SCOPE_KEY`. Without it, two boxes whose roots
    // were resolved by different rungs compare these readings with nothing
    // saying they did not measure the same concept.
    put(&mut section, HARNESS_SCOPE_KEY, kind.wire());

    section
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_env::env_lock;
    use qontinui_types::paths::WorkspaceRootKind;

    #[test]
    fn sanitize_url_strips_password() {
        let s = sanitize_url("postgres://user:supersecret@dbhost:5432/mydb").unwrap();
        assert!(!s.contains("supersecret"), "password leaked: {s}");
        assert!(!s.contains("user"), "username leaked: {s}");
        assert_eq!(s, "postgres://dbhost:5432");
    }

    #[test]
    fn sanitize_url_handles_no_port_no_userinfo() {
        let s = sanitize_url("redis://localhost").unwrap();
        assert_eq!(s, "redis://localhost");
    }

    #[test]
    fn sanitize_url_rejects_garbage() {
        assert!(sanitize_url("not a url").is_none());
    }

    // ---- repos ----------------------------------------------------------

    /// The three spellings of ONE repository must converge on ONE value.
    /// Without this, two boxes that merely cloned differently read as permanent
    /// drift that no apply can ever clear.
    #[test]
    fn sanitize_git_remote_converges_every_spelling_of_one_repo() {
        let canonical = "https://github.com/qontinui/qontinui-runner";
        for spelling in [
            "git@github.com:qontinui/qontinui-runner.git",
            "git@github.com:qontinui/qontinui-runner",
            "https://github.com/qontinui/qontinui-runner.git",
            "https://github.com/qontinui/qontinui-runner",
            "ssh://git@github.com/qontinui/qontinui-runner.git",
            "git://github.com/qontinui/qontinui-runner.git",
            "  https://github.com/qontinui/qontinui-runner/  ",
        ] {
            assert_eq!(
                sanitize_git_remote(spelling).as_deref(),
                Some(canonical),
                "{spelling} must normalize to {canonical}"
            );
        }
    }

    /// A token-bearing remote must never reach the envelope — the same
    /// structural userinfo strip `sanitize_url` performs.
    #[test]
    fn sanitize_git_remote_strips_a_token() {
        let got =
            sanitize_git_remote("https://x-access-token:ghp_secret@github.com/qontinui/x.git");
        assert_eq!(got.as_deref(), Some("https://github.com/qontinui/x"));
        assert!(!got.unwrap().contains("ghp_secret"));
    }

    /// A non-GitHub forge is preserved verbatim (host, port, and every path
    /// segment) — truncating a nested group would collapse two different
    /// repositories onto one key.
    #[test]
    fn sanitize_git_remote_preserves_other_forges_and_nested_groups() {
        assert_eq!(
            sanitize_git_remote("git@gitlab.example.com:team/sub/name.git").as_deref(),
            Some("https://gitlab.example.com/team/sub/name")
        );
        assert_eq!(
            sanitize_git_remote("ssh://git@forge.example.com:2222/owner/name.git").as_deref(),
            Some("https://forge.example.com:2222/owner/name")
        );
    }

    /// Unparseable input returns `None` so the CALLER can WARN. Silently
    /// dropping it is the failure the retired `database_url` sanitizer was
    /// written for, where a quiet `None` cost the `services` section its most
    /// important key.
    #[test]
    fn sanitize_git_remote_rejects_what_it_cannot_parse() {
        for bad in [
            "",
            "   ",
            "not a remote",
            "https://github.com",
            "github.com:",
        ] {
            assert!(
                sanitize_git_remote(bad).is_none(),
                "{bad:?} must not produce a value"
            );
        }
    }

    #[test]
    fn repo_key_is_owner_and_name_with_unsafe_chars_folded() {
        assert_eq!(
            repo_key("https://github.com/qontinui/qontinui-runner").as_deref(),
            Some("repo_qontinui_qontinui-runner")
        );
        // Deeper paths still key on the trailing owner/name pair; the full URL
        // stays the VALUE, so nothing is lost.
        assert_eq!(
            repo_key("https://gitlab.example.com/team/sub/name").as_deref(),
            Some("repo_sub_name")
        );
    }

    #[test]
    fn owner_allowlist_matches_case_insensitively() {
        let allow = vec!["QonTinui".to_string()];
        assert!(owner_matches(
            "https://github.com/qontinui/qontinui-stack",
            &allow
        ));
        assert!(!owner_matches("https://github.com/someone-else/x", &allow));
    }

    /// A synthetic workspace root: one canonical checkout, one LINKED WORKTREE
    /// of it, and one directory that is not a repository at all.
    fn repos_fixture(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "qontinui_repos_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // A real checkout with an `origin`.
        let repo = root.join("qontinui-runner");
        let r = git2::Repository::init(&repo).unwrap();
        r.remote("origin", "git@github.com:qontinui/qontinui-runner.git")
            .unwrap();

        // A LINKED WORKTREE of it — created through git's own worktree API, not
        // by hand-writing a `.git` file. On the operator box these outnumber
        // canonical checkouts 242 to 37, so this is the common case.
        //
        // The hand-written form is worse than useless here: pointing the marker
        // at the MAIN `.git` makes `Repository::open` return the main repo, so
        // `is_worktree()` is false and the entry is reported — with the same key
        // and value as the real checkout, which dedupes to one key and makes the
        // assertion below pass for entirely the wrong reason. A worktree needs a
        // commit to be created from, hence the empty initial commit.
        {
            let sig = git2::Signature::now("t", "t@t").unwrap();
            let tree = r
                .find_tree(r.index().unwrap().write_tree().unwrap())
                .unwrap();
            r.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }
        let wt_path = root.join("qontinui-runner-wt-something");
        let opts = git2::WorktreeAddOptions::new();
        r.worktree("wt-something", &wt_path, Some(&opts)).unwrap();
        // Guard the guard: if this ever stops being a worktree, the exclusion
        // test below is vacuous and must fail loudly rather than quietly pass.
        assert!(
            git2::Repository::open(&wt_path).unwrap().is_worktree(),
            "the fixture must produce a genuine linked worktree"
        );

        // Not a repository at all — the majority case under a real root.
        std::fs::create_dir_all(root.join("_cargo-targets")).unwrap();

        root
    }

    /// The whole point of the section: a canonical checkout is reported, and a
    /// linked worktree of it is NOT. A worktree shares its checkout's object
    /// store and dies with it, so counting one as "this repo is present" would
    /// tell a developer they have something they do not.
    #[test]
    fn collect_repos_reports_checkouts_and_excludes_linked_worktrees() {
        let root = repos_fixture("basic");
        let section = collect_repos_under(&root, &[]);

        assert_eq!(
            section
                .get("repo_qontinui_qontinui-runner")
                .and_then(Value::as_str),
            Some("https://github.com/qontinui/qontinui-runner"),
            "the canonical checkout must be reported, normalized"
        );
        assert_eq!(
            section.len(),
            1,
            "the linked worktree and the non-repo must contribute nothing: {section:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An EMPTY allowlist means no filter. An empty allowlist that suppressed
    /// everything would make an unconfigured box publish silence — and an absent
    /// fact being indistinguishable from "in sync" is what this section exists
    /// to end.
    #[test]
    fn an_empty_allowlist_filters_nothing() {
        let root = repos_fixture("empty_allow");
        assert_eq!(collect_repos_under(&root, &[]).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A non-empty allowlist drops non-matching owners — the filter that keeps
    /// a developer's personal checkouts from breaking `in_sync` server-side.
    #[test]
    fn a_non_matching_allowlist_drops_the_repo() {
        let root = repos_fixture("allow_filters");
        assert!(collect_repos_under(&root, &["someone-else".to_string()]).is_empty());
        assert_eq!(
            collect_repos_under(&root, &["qontinui".to_string()]).len(),
            1
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A checkout with no `origin` is a legitimate local-only repo, not an
    /// error: it contributes no key and does not abort the scan.
    #[test]
    fn a_checkout_without_an_origin_is_skipped_not_fatal() {
        let root = repos_fixture("no_origin");
        let orphan = root.join("local-only");
        git2::Repository::init(&orphan).unwrap();
        let section = collect_repos_under(&root, &[]);
        assert_eq!(
            section.len(),
            1,
            "only the origin-bearing repo: {section:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A root with no repositories under it yields an EMPTY section rather than
    /// an error — `collect_repos` then adds the provenance key, which is what
    /// stops `add_section` dropping a legitimately-empty observation.
    #[test]
    fn an_empty_root_yields_an_empty_section_not_a_failure() {
        let root = std::env::temp_dir().join(format!("qontinui_repos_bare_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(collect_repos_under(&root, &[]).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cargo_toml_value_reads_package_version() {
        let toml = "[package]\nname = \"x\"\nversion = \"1.2.3\"\n[dependencies]\nfoo = \"9\"\n";
        assert_eq!(
            cargo_toml_value(toml, "package", "version").as_deref(),
            Some("1.2.3")
        );
    }

    // -----------------------------------------------------------------
    // `versions` — the build-host manifest read is gone (plan
    // `2026-08-04-remove-hardcoded-machine-paths-from-product-code`,
    // slice 5 Phase 8).
    // -----------------------------------------------------------------

    /// A synthetic workspace root holding this repo's checkout and a
    /// `qontinui-web` sibling tree.
    ///
    /// Never the real machine layout, and pid/counter-scoped because this fleet
    /// runs `cargo test` from several worktrees at once. Cleanup is a `Drop`
    /// guard so a failing assertion does not leak the tree.
    struct WorkspaceFixture {
        root: std::path::PathBuf,
    }

    impl Drop for WorkspaceFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn workspace_fixture() -> WorkspaceFixture {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "qontinui_env_agent_versions_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        WorkspaceFixture { root }
    }

    impl WorkspaceFixture {
        /// This repo's own checkout, carrying the `package.json` the `node_*`
        /// keys describe.
        fn with_runner_tree(self) -> Self {
            let runner = self.root.join(RUNNER_REPO_DIR);
            std::fs::create_dir_all(&runner).unwrap();
            std::fs::write(
                runner.join("package.json"),
                r#"{"name":"synthetic-runner","version":"9.9.9",
                    "dependencies":{"next":"^15.0.0"},
                    "devDependencies":{"typescript":"^5.4.0"}}"#,
            )
            .unwrap();
            self
        }

        /// The `qontinui-web` sibling, carrying the backend pyproject the
        /// `python_constraint` key is read from — and a frontend `package.json`
        /// that must NOT be picked up for the `node_*` keys.
        fn with_web_tree(self) -> Self {
            let frontend = self.root.join(WEB_REPO_DIR).join("frontend");
            let backend = self.root.join(WEB_REPO_DIR).join("backend");
            std::fs::create_dir_all(&frontend).unwrap();
            std::fs::create_dir_all(&backend).unwrap();
            std::fs::write(
                frontend.join("package.json"),
                r#"{"name":"synthetic-frontend","version":"0.0.1",
                    "dependencies":{"next":"^99.0.0"}}"#,
            )
            .unwrap();
            std::fs::write(
                backend.join("pyproject.toml"),
                "[tool.poetry.dependencies]\npython = \"^3.12\"\n",
            )
            .unwrap();
            self
        }

        /// Overwrite the web backend's `pyproject.toml`. Requires
        /// [`Self::with_web_tree`] to have created the directory.
        fn with_backend_pyproject(self, contents: &str) -> Self {
            let backend = self.root.join(WEB_REPO_DIR).join("backend");
            std::fs::write(backend.join("pyproject.toml"), contents).unwrap();
            self
        }
    }

    // ---- python dependency capture: Half A (declared) + Half B (installed) ----

    /// A pyproject in the shape the web backend actually uses: PEP 621 metadata
    /// with `dynamic = ["dependencies"]`, and poetry's own dependency table
    /// carrying the interpreter constraint plus the direct deps — including
    /// both spellings poetry allows (a bare string and an extras table) and a
    /// path dep, which has no version constraint to publish.
    const SYNTHETIC_BACKEND_PYPROJECT: &str = r#"
[project]
name = "backend"
version = "0.1.0"
dynamic = ["dependencies"]

[tool.poetry.dependencies]
python = ">=3.12,<3.15"
fastapi = "^0.136"
python-multipart = ">=0.0.9"
Pillow = "^12"
uvicorn = {extras = ["standard"], version = "^0.38"}
qontinui-schemas = {path = "../../qontinui-schemas", develop = true}

[tool.poetry.group.dev.dependencies]
pytest = "^8.0"
"#;

    fn python_dep_keys(section: &Section) -> Vec<String> {
        section
            .keys()
            .filter(|k| k.starts_with("python_dep_") && !k.starts_with("python_dep__"))
            .cloned()
            .collect()
    }

    /// **Half A is vocabulary parity with `node_dep_*`, which stores the
    /// DECLARED RANGE.** The value must be the constraint as written in the
    /// manifest, never a resolved or installed version: qontinui-web registers
    /// `python_dep_` as a repo-derived prefix, and a derived key is excluded
    /// from the `in_sync` oracle — so shipping installed-version semantics under
    /// this prefix would publish the one thing that matters at a severity that
    /// hides it.
    #[test]
    fn python_dep_keys_carry_the_declared_constraint_like_node_dep() {
        let f = workspace_fixture()
            .with_web_tree()
            .with_backend_pyproject(SYNTHETIC_BACKEND_PYPROJECT);
        let mut section = Section::new();
        put_python_declared_deps(&mut section, Some(&f.root));

        assert_eq!(
            section.get(PYTHON_DEP_SOURCE_KEY).and_then(|v| v.as_str()),
            Some("pyproject"),
        );

        // Declared ranges, verbatim.
        assert_eq!(
            section.get("python_dep_fastapi").and_then(|v| v.as_str()),
            Some("^0.136"),
        );
        // Name normalization: PEP 503 lowercases and collapses separators, so
        // `python-multipart` and `Pillow` land on stable keys.
        assert_eq!(
            section
                .get("python_dep_python_multipart")
                .and_then(|v| v.as_str()),
            Some(">=0.0.9"),
        );
        assert_eq!(
            section.get("python_dep_pillow").and_then(|v| v.as_str()),
            Some("^12"),
        );
        // Poetry's table spelling: the constraint is the `version` field, and
        // the extras list is not a version.
        assert_eq!(
            section.get("python_dep_uvicorn").and_then(|v| v.as_str()),
            Some("^0.38"),
        );

        // A path dep has no comparable constraint — no key rather than a
        // fabricated one.
        assert!(
            !section.contains_key("python_dep_qontinui_schemas"),
            "a path dep has no version constraint to publish"
        );
        // The interpreter constraint is `python_constraint`'s job, not a dep.
        assert!(!section.contains_key("python_dep_python"));
        // Dev group is out of scope, mirroring `node_dep_*`.
        assert!(!section.contains_key("python_dep_pytest"));

        assert_eq!(python_dep_keys(&section).len(), 4);
    }

    /// Half A provenance names the source ACTUALLY read on every rung, and each
    /// "read nothing" rung is a DIFFERENT value — so an unread box is
    /// distinguishable from one whose manifest declares nothing.
    #[test]
    fn python_dep_source_reports_the_source_actually_read() {
        assert_eq!(
            resolve_python_declared(None).0,
            PythonDepSource::WorkspaceUnresolved
        );

        let bare = workspace_fixture();
        assert_eq!(
            resolve_python_declared(Some(&bare.root)).0,
            PythonDepSource::PyprojectAbsent
        );

        let broken = workspace_fixture()
            .with_web_tree()
            .with_backend_pyproject("not { toml [[");
        assert_eq!(
            resolve_python_declared(Some(&broken.root)).0,
            PythonDepSource::PyprojectUnreadable
        );

        let good = workspace_fixture()
            .with_web_tree()
            .with_backend_pyproject(SYNTHETIC_BACKEND_PYPROJECT);
        assert_eq!(
            resolve_python_declared(Some(&good.root)).0,
            PythonDepSource::Pyproject
        );

        // A manifest that resolved but declares nothing beside `python`: the
        // source says `pyproject` and there are simply no dep keys — a
        // different observation from every rung above.
        let empty = workspace_fixture()
            .with_web_tree()
            .with_backend_pyproject("[tool.poetry.dependencies]\npython = \"^3.12\"\n");
        let (source, declared) = resolve_python_declared(Some(&empty.root));
        assert_eq!(source, PythonDepSource::Pyproject);
        assert!(declared.is_empty());

        let wires = [
            PythonDepSource::Pyproject,
            PythonDepSource::PyprojectPep621,
            PythonDepSource::PyprojectHybrid,
            PythonDepSource::PyprojectUnreadable,
            PythonDepSource::PyprojectAbsent,
            PythonDepSource::WorkspaceUnresolved,
        ]
        .map(|s| s.wire());
        let unique: std::collections::BTreeSet<&str> = wires.iter().copied().collect();
        assert_eq!(unique.len(), wires.len(), "wire strings must be distinct");
    }

    /// The scope hazard `workspace_package_json` documents, applied to python:
    /// `python_dep_<name>` carries no repo qualifier, so it must describe
    /// exactly ONE tree — the same tree `python_constraint` reads. A pyproject
    /// anywhere else is never a substitute, and the resolver never climbs out
    /// of the workspace root.
    #[test]
    fn python_dep_scope_is_the_web_backend_and_never_walks() {
        let f = workspace_fixture().with_runner_tree();
        std::fs::write(f.root.join("pyproject.toml"), SYNTHETIC_BACKEND_PYPROJECT).unwrap();
        std::fs::write(
            f.root.join(RUNNER_REPO_DIR).join("pyproject.toml"),
            SYNTHETIC_BACKEND_PYPROJECT,
        )
        .unwrap();

        assert_eq!(
            web_backend_pyproject(&f.root),
            None,
            "only the web backend's own pyproject counts"
        );
        assert_eq!(
            resolve_python_declared(Some(&f.root)).0,
            PythonDepSource::PyprojectAbsent,
            "a decoy pyproject elsewhere must not be adopted"
        );
    }

    /// A backend that migrates off poetry's dependency table to PEP 621 must
    /// degrade to a DIFFERENT key set, never to a silently empty capture that
    /// reports clean. The value stays a declared constraint on that path too,
    /// and the dialect is reported so the two spellings are never conflated.
    #[test]
    fn declared_deps_fall_back_to_pep_621_when_poetry_table_is_absent() {
        let pep621: toml::Value = toml::from_str(
            r#"
[project]
name = "backend"
dependencies = [
  "fastapi>=0.136",
  "redis[hiredis] ~= 5.0",
  "pillow ; python_version >= '3.12'",
  "sqlalchemy",
]
"#,
        )
        .unwrap();
        assert_eq!(
            python_declared_deps(&pep621),
            (
                DeclarationDialect::Pep621,
                vec![
                    ("fastapi".to_string(), ">=0.136".to_string()),
                    // An environment marker says WHEN the dep applies, not
                    // which version, so it is dropped rather than published.
                    ("pillow".to_string(), "*".to_string()),
                    // The extras group is stripped; the specifier survives.
                    ("redis".to_string(), "~= 5.0".to_string()),
                    // No specifier at all — `*` is poetry's own spelling for
                    // "any", honest where an empty string would look like a
                    // missing value.
                    ("sqlalchemy".to_string(), "*".to_string()),
                ]
            )
        );

        // The poetry table is the declaration list only when
        // `[project].dependencies` does not exist — the real backend's shape,
        // where `[project]` says `dynamic = ["dependencies"]` and delegates.
        let pure_poetry: toml::Value = toml::from_str(
            "[project]\ndynamic = [\"dependencies\"]\n\
             [tool.poetry.dependencies]\npython = \"^3.12\"\nfastapi = \"^0.136\"\n",
        )
        .unwrap();
        assert_eq!(
            python_declared_deps(&pure_poetry),
            (
                DeclarationDialect::Poetry,
                vec![("fastapi".to_string(), "^0.136".to_string())]
            )
        );

        // When BOTH tables carry entries, `[project]` is the list and the
        // poetry table is overrides — so the poetry-only entry must NOT be the
        // published set, and the dialect must say a hybrid was read.
        let both: toml::Value = toml::from_str(
            "[project]\ndependencies = [\"wrong-one\"]\n\
             [tool.poetry.dependencies]\npython = \"^3.12\"\nfastapi = \"^0.136\"\n",
        )
        .unwrap();
        assert_eq!(
            python_declared_deps(&both),
            (
                DeclarationDialect::Hybrid,
                vec![("wrong_one".to_string(), "*".to_string())]
            ),
            "`[project].dependencies` is the list wherever it exists"
        );

        // …but an override-only poetry table must FALL THROUGH to PEP 621, not
        // report "read fine, declares nothing". Poetry 2.x's hybrid layout
        // keeps the poetry table for source/constraint overrides while the real
        // list lives in `[project]`; returning the empty subset there would be
        // silence reading as success one layer down.
        let hybrid: toml::Value = toml::from_str(
            "[project]\ndependencies = [\"fastapi>=0.136\", \"redis>=5\"]\n\
             [tool.poetry.dependencies]\npython = \"^3.12\"\n",
        )
        .unwrap();
        assert_eq!(
            python_declared_deps(&hybrid),
            (
                DeclarationDialect::Pep621,
                vec![
                    ("fastapi".to_string(), ">=0.136".to_string()),
                    ("redis".to_string(), ">=5".to_string()),
                ]
            ),
            "an override-only poetry table must not hide the real declaration list"
        );

        // A Poetry 2.x override that CARRIES a version is the case the
        // empty-only fall-through missed: it yields a non-empty poetry vector,
        // so preferring the poetry table would publish that one key and
        // silently drop the real `[project]` list while still reporting "read
        // fine". `[project].dependencies` wins wherever it exists, and the
        // hybrid is reported as its own dialect.
        let hybrid_with_version: toml::Value = toml::from_str(
            "[project]\ndependencies = [\"fastapi>=0.136\", \"torch>=2\"]\n\
             [tool.poetry.dependencies]\ntorch = {version = \"^2\", source = \"cpu\"}\n",
        )
        .unwrap();
        assert_eq!(
            python_declared_deps(&hybrid_with_version),
            (
                DeclarationDialect::Hybrid,
                vec![
                    ("fastapi".to_string(), ">=0.136".to_string()),
                    ("torch".to_string(), ">=2".to_string()),
                ]
            ),
            "a versioned override must not shrink the capture to itself"
        );

        // PEP 508 direct references are DROPPED whole. They are not version
        // constraints (the poetry branch already refuses the equivalent), a
        // `file://` URL is a machine-local absolute path, and a `git+ssh://`
        // URL would put userinfo on the wire without ever passing
        // `sanitize_url` — the file's single credential choke point.
        let direct_refs: toml::Value = toml::from_str(
            "[project]\ndependencies = [\
             \"qontinui-schemas @ file:///D:/qontinui-root/qontinui-schemas\", \
             \"secretpkg @ git+ssh://git:hunter2@example.com/o/r.git\", \
             \"fastapi>=0.136\"]\n",
        )
        .unwrap();
        let (dialect, deps) = python_declared_deps(&direct_refs);
        assert_eq!(dialect, DeclarationDialect::Pep621);
        assert_eq!(
            deps,
            vec![("fastapi".to_string(), ">=0.136".to_string())],
            "direct-reference requirements must contribute no key at all"
        );
        let rendered = format!("{deps:?}");
        assert!(
            !rendered.contains("qontinui-root"),
            "machine-local path leaked: {rendered}"
        );
        assert!(
            !rendered.contains("hunter2"),
            "credential leaked: {rendered}"
        );

        // Two requirements collapsing onto ONE normalized key (markers are
        // stripped) publish NOTHING for that key: there is no honest single
        // value, and `put` is a map insert, so last-write-wins would present a
        // conditional declaration as the unconditional truth.
        let collide: toml::Value = toml::from_str(
            "[project]\ndependencies = [\
             \"redis>=5 ; python_version<'3.12'\", \
             \"redis>=6 ; python_version>='3.12'\", \
             \"fastapi>=0.136\"]\n",
        )
        .unwrap();
        assert_eq!(
            python_declared_deps(&collide).1,
            vec![("fastapi".to_string(), ">=0.136".to_string())],
            "a normalized-name collision must drop the key, not pick a winner"
        );
    }

    /// **Half B is the half that closes the gap, and it must not be swallowed.**
    /// qontinui-web classifies derived keys by `str.startswith("python_dep_")`;
    /// any installed-inventory key under that prefix would be scored `info` and
    /// excluded from `in_sync`, which is the exact failure this half exists to
    /// prevent.
    ///
    /// Asserted BEHAVIOURALLY, on the keys actually emitted into a section
    /// rather than on the constants. Checking the constants would pass for
    /// someone who wrote `put(section, "python_dep_installed_count", …)` with a
    /// literal — breaking the highest-stakes invariant in this change while the
    /// test named after it stayed green.
    #[test]
    fn installed_keys_use_a_prefix_the_derived_rule_cannot_swallow() {
        let f = workspace_fixture()
            .with_web_tree()
            .with_backend_pyproject(SYNTHETIC_BACKEND_PYPROJECT);
        let mut section = Section::new();
        put_python_declared_deps(&mut section, Some(&f.root));
        put_python_installed(&mut section, &unusable_scope(ProbeScopeKind::Default));

        // Everything Half B emitted must be OUTSIDE the derived prefix.
        let installed: Vec<&String> = section
            .keys()
            .filter(|k| k.starts_with("python_installed_"))
            .collect();
        assert!(
            !installed.is_empty(),
            "Half B must emit keys even when it cannot measure"
        );
        for key in &installed {
            assert!(
                !key.starts_with("python_dep_"),
                "{key} would be classified repo-derived and hidden from in_sync"
            );
        }

        // And the converse: EVERY key under the derived prefix is either Half
        // A's provenance marker or one of the declarations Half A resolved.
        // Nothing else may hide there — an installed-inventory key smuggled
        // under this prefix is the failure this test exists to catch.
        let declared = resolve_python_declared(Some(&f.root)).1;
        for key in section.keys().filter(|k| k.starts_with("python_dep_")) {
            if key == PYTHON_DEP_SOURCE_KEY {
                continue;
            }
            let name = key.strip_prefix("python_dep_").unwrap();
            assert!(
                declared.iter().any(|(n, _)| n == name),
                "{key} is under the derived prefix but is not a resolved declaration"
            );
        }

        // Half A's meta key is the opposite case: it MUST share the derived
        // prefix so ONE server registration covers it, and no package name can
        // forge it.
        assert!(PYTHON_DEP_SOURCE_KEY.starts_with("python_dep__"));
        assert!(section.contains_key(PYTHON_DEP_SOURCE_KEY));
        for raw in [
            "source",
            "lock-digest",
            "lock__digest",
            "lock..digest",
            "LOCK_-_DIGEST",
            "_source",
            "source_",
        ] {
            let key = format!("python_dep_{}", normalize_python_dep_name(raw));
            assert!(
                !key.starts_with("python_dep__"),
                "package name {raw:?} forged a meta key: {key}"
            );
        }
        assert_eq!(normalize_python_dep_name("Pillow"), "pillow");
        assert_eq!(
            normalize_python_dep_name("opencv-python.headless"),
            "opencv_python_headless"
        );
        assert_eq!(normalize_python_dep_name("--"), "");
    }

    /// A scope whose root cannot be used, so Half B exercises an unmeasurable
    /// rung deterministically instead of whatever python this box happens to
    /// have.
    fn unusable_scope(kind: ProbeScopeKind) -> ProbeScope {
        ProbeScope {
            root: Some(
                std::env::temp_dir()
                    .join("qontinui_no_such_scope_root")
                    .join(std::process::id().to_string()),
            ),
            rejected: None,
            kind,
        }
    }

    /// Half B reads a real installed inventory: the script's document produces a
    /// digest over the whole set at a FIXED key cost, and the digest moves for
    /// any package difference — which is what makes a box whose environment
    /// differs report drifted rather than clean.
    #[test]
    fn installed_inventory_digests_the_whole_environment_at_fixed_cost() {
        let doc = r#"{"venv": false, "py": "3.12", "packages":
            {"requests": "2.32.3", "Pillow": "12.1.0", "fastapi": "0.136.2"}}"#;
        let inventory = inventory_from_outcome(CaptureOutcome::Ok(doc.to_string()));
        assert_eq!(inventory.probe, PythonInventoryProbe::Measured);
        assert_eq!(inventory.env_kind, PythonEnvKind::NotVenv);
        let (digest, count) = inventory.measured.clone().expect("a parsed doc measures");
        assert_eq!(count, 3);
        assert_eq!(digest.len(), 64, "full sha256 hex, got {digest}");
        assert!(digest.chars().all(|c| c.is_ascii_hexdigit()));

        // Order- and case-independent: the digest is a function of the SET.
        let reordered = r#"{"venv": false, "py": "3.12", "packages":
            {"fastapi": "0.136.2", "pillow": "12.1.0", "requests": "2.32.3"}}"#;
        assert_eq!(
            inventory_from_outcome(CaptureOutcome::Ok(reordered.to_string())).measured,
            inventory.measured,
            "case + order differences are not environment differences"
        );

        // ONE package at a different version moves it — the exit condition.
        let bumped = doc.replace("2.32.3", "2.32.4");
        assert_ne!(
            inventory_from_outcome(CaptureOutcome::Ok(bumped)).measured,
            inventory.measured,
            "a differing installed package must not read as clean"
        );
        // …and so does one extra package.
        let extra = r#"{"venv": false, "py": "3.12", "packages":
            {"requests": "2.32.3", "Pillow": "12.1.0", "fastapi": "0.136.2",
             "numpy": "2.3.0"}}"#;
        assert_ne!(
            inventory_from_outcome(CaptureOutcome::Ok(extra.to_string())).measured,
            inventory.measured,
        );

        // The digest framing is INJECTIVE. With `name==version` joining, a
        // version carrying the framing bytes could make two different sets hash
        // identically; length-prefixing makes that impossible.
        let a = [("a".to_string(), "1\nb==2".to_string())];
        let b = [
            ("a".to_string(), "1".to_string()),
            ("b".to_string(), "2".to_string()),
        ];
        assert_ne!(
            python_package_set_digest(&a),
            python_package_set_digest(&b),
            "digest framing must be unambiguous"
        );
    }

    /// The comparability GATE. The interpreter comes off the inherited PATH, so
    /// a venv and a system interpreter on ONE box produce different digests;
    /// `python_installed_env_kind` is what makes that refusable instead of
    /// silently comparable. It must come from the interpreter itself, so it can
    /// never disagree with the digest it certifies, and it must be `unknown` —
    /// never `system` — when nothing was measured.
    #[test]
    fn env_kind_gates_digest_comparability_and_is_never_assumed() {
        let venv = inventory_from_outcome(CaptureOutcome::Ok(
            r#"{"venv": true, "py": "3.12", "packages": {"fastapi": "0.136.2"}}"#.to_string(),
        ));
        let system = inventory_from_outcome(CaptureOutcome::Ok(
            r#"{"venv": false, "py": "3.12", "packages": {"fastapi": "0.136.2"}}"#.to_string(),
        ));
        assert_eq!(venv.env_kind, PythonEnvKind::Venv);
        assert_eq!(system.env_kind, PythonEnvKind::NotVenv);
        // Same packages: the digest CANNOT distinguish them, which is exactly
        // why the gate has to be a separate published key.
        assert_eq!(venv.measured, system.measured);
        assert_ne!(venv.env_kind.wire(), system.env_kind.wire());

        // A document missing EITHER half of the gate is UNPARSEABLE, not
        // "assume not_venv" / "assume some version". Defaulting either would
        // invent a comparability verdict.
        for missing in [
            r#"{"py": "3.12", "packages": {"fastapi": "0.136.2"}}"#,
            r#"{"venv": false, "packages": {"fastapi": "0.136.2"}}"#,
        ] {
            assert_eq!(
                inventory_from_outcome(CaptureOutcome::Ok(missing.to_string())).probe,
                PythonInventoryProbe::UnparseableOutput,
                "for {missing}",
            );
        }

        // `not_venv` is a WEAK statement — it means only "not a venv", and
        // conda/pyenv/second-system pythons all land there. The interpreter
        // version is the second half of the gate, and it comes from the same
        // invocation so it cannot disagree with the digest it labels.
        assert_eq!(venv.interpreter.as_deref(), Some("3.12"));
        let other_minor = inventory_from_outcome(CaptureOutcome::Ok(
            r#"{"venv": false, "py": "3.13", "packages": {"fastapi": "0.136.2"}}"#.to_string(),
        ));
        assert_eq!(other_minor.env_kind, system.env_kind);
        assert_eq!(other_minor.measured, system.measured);
        assert_ne!(
            other_minor.interpreter, system.interpreter,
            "two minors with identical packages must not pass the gate as comparable"
        );

        // Nothing measured => no interpreter claim at all.
        assert!(inventory_from_outcome(CaptureOutcome::SpawnFailed)
            .interpreter
            .is_none());

        // Nothing measured => `unknown`, on every unmeasurable rung.
        for outcome in [
            CaptureOutcome::SpawnFailed,
            CaptureOutcome::NonZeroExit,
            CaptureOutcome::TimedOut,
            CaptureOutcome::Ok("not json".to_string()),
        ] {
            assert_eq!(
                inventory_from_outcome(outcome.clone()).env_kind,
                PythonEnvKind::Unknown,
                "for {outcome:?}: an unmeasured environment has no kind"
            );
        }
        let wires = [
            PythonEnvKind::Venv,
            PythonEnvKind::NotVenv,
            PythonEnvKind::Unknown,
        ]
        .map(|k| k.wire());
        let unique: std::collections::BTreeSet<&str> = wires.iter().copied().collect();
        assert_eq!(unique.len(), wires.len());
    }

    /// **The negative case — the one that matters more.** "Measured, and the
    /// environment is empty" must be distinguishable on the wire from "could
    /// not measure", or a box that was never measured reads exactly like a box
    /// that agrees with canonical.
    #[test]
    fn unmeasurable_environment_is_distinguishable_from_a_measured_empty_one() {
        // Measured, empty: the probe names the method, the count STATES zero,
        // and a digest (of the empty set) exists.
        let measured = inventory_from_outcome(CaptureOutcome::Ok(
            r#"{"venv":false,"py":"3.12","packages":{}}"#.to_string(),
        ));
        assert_eq!(measured.probe, PythonInventoryProbe::Measured);
        let (empty_digest, count) = measured.measured.clone().expect("an empty set is measured");
        assert_eq!(count, 0, "a parsed-but-empty environment must STATE zero");
        assert_eq!(empty_digest, python_package_set_digest(&[]));

        // Every unmeasurable rung: a DIFFERENT reason, and NO count and NO
        // digest — so it can never be misread as zero packages.
        for (outcome, expected) in [
            (
                CaptureOutcome::SpawnFailed,
                PythonInventoryProbe::PythonAbsent,
            ),
            (
                CaptureOutcome::NonZeroExit,
                PythonInventoryProbe::ProbeFailed,
            ),
            (CaptureOutcome::TimedOut, PythonInventoryProbe::ProbeTimeout),
            // Exited 0, but the output is not the contract we can read. A
            // changed interpreter script, NOT an empty environment.
            (
                CaptureOutcome::Ok("Package  Version\n-------  -------".to_string()),
                PythonInventoryProbe::UnparseableOutput,
            ),
            (
                CaptureOutcome::Ok("[\"not\", \"an object\"]".to_string()),
                PythonInventoryProbe::UnparseableOutput,
            ),
        ] {
            let inventory = inventory_from_outcome(outcome.clone());
            assert_eq!(inventory.probe, expected, "for {outcome:?}");
            assert!(
                inventory.measured.is_none(),
                "{expected:?} must publish neither a count nor a digest"
            );
            assert_ne!(
                inventory.probe.wire(),
                measured.probe.wire(),
                "an unmeasurable box must not share the measured box's provenance"
            );
        }

        let wires = [
            PythonInventoryProbe::Measured,
            PythonInventoryProbe::ScopeUnusable,
            PythonInventoryProbe::PythonAbsent,
            PythonInventoryProbe::ProbeFailed,
            PythonInventoryProbe::ProbeTimeout,
            PythonInventoryProbe::UnparseableOutput,
        ]
        .map(|p| p.wire());
        let unique: std::collections::BTreeSet<&str> = wires.iter().copied().collect();
        assert_eq!(unique.len(), wires.len(), "wire strings must be distinct");
    }

    /// **A child that outruns the pipe buffer must not stall the probe.**
    ///
    /// `run_bounded_capture` used to leave both pipes attached and read stdout
    /// only after `try_wait` reported exit. A pipe holds 64 KiB, so a child
    /// writing past that blocked in `write`, never exited, and the probe
    /// reported `probe_timeout` — degrading on exactly the large environments
    /// Half B most needs to measure. Nothing caught it because no test ever
    /// produced more than a version string.
    ///
    /// This drives a REAL child well past the buffer, so a regression to
    /// poll-then-read fails here rather than in production.
    #[test]
    fn bounded_capture_survives_a_child_that_outruns_the_pipe_buffer() {
        let dir = std::env::temp_dir().join(format!(
            "qontinui_probe_flood_{}_{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let payload = dir.join("payload.txt");
        // 256 KiB — four times the 64 KiB pipe capacity, so the old shape
        // deadlocks rather than merely coming close.
        let line = "x".repeat(255);
        let body: String = std::iter::repeat_n(line.as_str(), 1024)
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&payload, &body).unwrap();
        let payload_str = payload.to_string_lossy().to_string();

        #[cfg(windows)]
        let (cmd, args) = ("cmd", vec!["/c", "type", payload_str.as_str()]);
        #[cfg(not(windows))]
        let (cmd, args) = ("cat", vec![payload_str.as_str()]);

        // A budget short enough that a genuine deadlock cannot masquerade as a
        // slow box: copying 256 KiB is milliseconds' work.
        let outcome = run_bounded_capture(cmd, &args, None, Duration::from_secs(20));
        let _ = std::fs::remove_dir_all(&dir);

        match outcome {
            CaptureOutcome::Ok(out) => assert!(
                out.len() >= 200_000,
                "stdout was truncated: got {} bytes, expected the whole payload",
                out.len()
            ),
            other => panic!(
                "a child writing 256 KiB must complete, not {other:?} — \
                 stdout is not being drained concurrently"
            ),
        }
    }

    /// Half B publishes its own scope kind rather than leaning on
    /// `probe_scope_kind`, which the server classifies derived — a difference
    /// there is scored `info` and would let two boxes that measured
    /// incomparable scopes still read as agreeing. The three unconditional keys
    /// are written on every rung, including the unmeasurable ones.
    #[test]
    fn installed_capture_always_states_provenance_scope_and_env_kind() {
        for kind in [
            ProbeScopeKind::Declared,
            ProbeScopeKind::Default,
            ProbeScopeKind::Inherited,
        ] {
            let scope = unusable_scope(kind);
            let mut section = Section::new();
            put_python_installed(&mut section, &scope);

            assert_eq!(
                section
                    .get(PYTHON_INSTALLED_SCOPE_KEY)
                    .and_then(|v| v.as_str()),
                Some(kind.wire()),
                "the scope kind must be stated, not inherited from probe_scope_kind"
            );
            // An unusable scope is reported AS SUCH — not as "python absent",
            // which would assert something this rung never tested.
            assert_eq!(
                section
                    .get(PYTHON_INSTALLED_PROBE_KEY)
                    .and_then(|v| v.as_str()),
                Some("scope_unusable"),
            );
            assert_eq!(
                section
                    .get(PYTHON_INSTALLED_ENV_KIND_KEY)
                    .and_then(|v| v.as_str()),
                Some("unknown"),
                "an unmeasured environment must not be labelled `not_venv`"
            );
            assert!(
                !section.contains_key(PYTHON_INSTALLED_INTERPRETER_KEY),
                "an unmeasured environment must not claim an interpreter"
            );
            // Nothing measured, so neither measurement key may appear.
            assert!(!section.contains_key(PYTHON_INSTALLED_COUNT_KEY));
            assert!(!section.contains_key(PYTHON_INSTALLED_DIGEST_KEY));
            // Nothing here may leak a machine-local path.
            let json = serde_json::to_string(&section).unwrap();
            assert!(
                !json.contains("qontinui_no_such_scope_root"),
                "a probe path must never reach the wire: {json}"
            );
        }
    }

    /// Both provenance keys are present on a REAL capture no matter how this
    /// box resolves — the whole point of hoisting Half A out of the `if let`
    /// and writing Half B's three keys unconditionally.
    #[test]
    fn collect_versions_always_publishes_both_provenance_keys() {
        let _amb = crate::test_env::isolated_ambient();
        // `collect_versions` now returns a `VersionsCapture`; this test asserts
        // over the section half only — the unknown set is covered separately.
        let section = collect_versions().section;

        let source = section
            .get(PYTHON_DEP_SOURCE_KEY)
            .and_then(|v| v.as_str())
            .expect("python_dep__source must be present on every capture");
        assert!(
            [
                "pyproject",
                "pyproject_pep621",
                "pyproject_hybrid",
                "pyproject_unreadable",
                "pyproject_absent",
                "workspace_unresolved",
            ]
            .contains(&source),
            "unknown Half A provenance {source}"
        );

        let probe = section
            .get(PYTHON_INSTALLED_PROBE_KEY)
            .and_then(|v| v.as_str())
            .expect("python_installed_probe must be present on every capture");
        assert!(
            [
                "measured",
                "scope_unusable",
                "python_absent",
                "probe_failed",
                "probe_timeout",
                "unparseable_output",
            ]
            .contains(&probe),
            "unknown Half B provenance {probe}"
        );

        // Measurement keys track the probe verdict exactly: present iff
        // measured. This is the invariant that keeps "not measured" from ever
        // rendering as an agreeing box.
        let measured = probe == "measured";
        assert_eq!(section.contains_key(PYTHON_INSTALLED_COUNT_KEY), measured);
        assert_eq!(section.contains_key(PYTHON_INSTALLED_DIGEST_KEY), measured);
        assert!(section.contains_key(PYTHON_INSTALLED_SCOPE_KEY));

        // The comparability gate is always stated, and is only a real kind when
        // something was actually measured.
        let env_kind = section
            .get(PYTHON_INSTALLED_ENV_KIND_KEY)
            .and_then(|v| v.as_str())
            .expect("the comparability gate must be present on every capture");
        assert!(["venv", "not_venv", "unknown"].contains(&env_kind));
        assert_eq!(env_kind != "unknown", measured);
        assert_eq!(
            section.contains_key(PYTHON_INSTALLED_INTERPRETER_KEY),
            measured,
            "the interpreter half of the gate tracks the probe verdict too"
        );
    }

    /// `runner_crate_version` and `tauri` are properties of the BINARY, baked at
    /// compile time. They used to be parsed at runtime out of the build host's
    /// `Cargo.toml` — a path that need not exist on the box running the binary.
    /// Neither key may go absent, and neither may depend on any file.
    #[test]
    fn binary_versions_are_baked_and_never_read_from_a_manifest_on_disk() {
        let mut section = Section::new();
        put_binary_versions(&mut section);

        let crate_version = section
            .get("runner_crate_version")
            .and_then(|v| v.as_str())
            .expect("runner_crate_version must always be present");
        assert!(
            crate_version.contains('.'),
            "expected a semver-ish crate version, got {crate_version:?}"
        );

        let tauri_version = section
            .get("tauri")
            .and_then(|v| v.as_str())
            .expect("tauri must always be present");
        assert!(
            tauri_version.contains('.'),
            "expected the LINKED tauri version, got {tauri_version:?}"
        );
        // The old value was the declared RANGE out of the build host's manifest
        // (`"2.5"` — two components). The linked crate always reports a concrete
        // major.minor.patch.
        assert!(
            tauri_version.split('.').count() >= 3,
            "must be the linked crate's version, not a declared range: {tauri_version:?}"
        );
    }

    /// The repo-tree keys come from the INJECTED workspace root, never from
    /// the tree the binary was built in.
    #[test]
    fn sibling_tree_versions_read_the_injected_workspace_root() {
        let f = workspace_fixture().with_runner_tree().with_web_tree();
        let mut section = Section::new();
        put_sibling_tree_versions(&mut section, &f.root);

        assert_eq!(
            section.get("node_package_name").and_then(|v| v.as_str()),
            Some("synthetic-runner")
        );
        assert_eq!(
            section.get("node_package_version").and_then(|v| v.as_str()),
            Some("9.9.9")
        );
        assert_eq!(
            section.get("node_dep_next").and_then(|v| v.as_str()),
            Some("^15.0.0")
        );
        assert_eq!(
            section.get("node_dep_typescript").and_then(|v| v.as_str()),
            Some("^5.4.0"),
            "devDependencies are a fallback source for the high-signal deps"
        );
        assert_eq!(
            section.get("python_constraint").and_then(|v| v.as_str()),
            Some("^3.12")
        );
    }

    /// A machine with no source checkout under the root omits every
    /// sibling-tree key — the section's contract is "missing inputs → key
    /// absent, never an error".
    ///
    /// This also pins the no-upward-walk property: the fixture root lives inside
    /// the system temp dir, so a walk would happily report some ancestor's
    /// `package.json` as this machine's.
    #[test]
    fn sibling_tree_versions_omit_every_key_when_the_root_has_no_checkouts() {
        let f = workspace_fixture();
        let mut section = Section::new();
        put_sibling_tree_versions(&mut section, &f.root);
        assert!(
            section.is_empty(),
            "an empty workspace root must contribute nothing, got {section:?}"
        );
    }

    /// The `node_*` keys describe THIS binary's node package, so the manifest is
    /// this repo's own — never the `qontinui-web` frontend's (whose values would
    /// leave `node_package_name` naming a different package from the
    /// `runner_crate_version` beside it) and never a `package.json` sitting at
    /// the workspace root. Neither probe ever leaves the root.
    #[test]
    fn workspace_package_json_is_this_repos_own_and_never_walks_up() {
        let f = workspace_fixture().with_runner_tree().with_web_tree();
        std::fs::write(f.root.join("package.json"), r#"{"name":"root-level"}"#).unwrap();
        assert_eq!(
            workspace_package_json(&f.root),
            Some(f.root.join(RUNNER_REPO_DIR).join("package.json"))
        );

        // A workspace with the web sibling but NO runner checkout yields no
        // manifest at all — the frontend's is never a substitute.
        let web_only = workspace_fixture().with_web_tree();
        assert_eq!(workspace_package_json(&web_only.root), None);

        let bare = workspace_fixture();
        assert_eq!(
            workspace_package_json(&bare.root),
            None,
            "no manifest under the root means no key — never an ancestor's"
        );
        assert_eq!(web_backend_pyproject(&bare.root), None);
    }

    /// Secret-safety: a secret-bearing env var contributes only its NAME, never
    /// the value, to the env_contract section.
    #[test]
    fn secret_safety_env_contract_emits_name_not_value() {
        let _env_lock = env_lock();
        let var = "QONTINUI_SECRET_TOKEN_TEST_UNIQUE";
        std::env::set_var(var, "supersecret123");
        let section = collect_env_contract();
        std::env::remove_var(var);

        // Name present, value "present".
        assert_eq!(
            section.get(var).and_then(|v| v.as_str()),
            Some("present"),
            "allowlisted var name should be captured as present"
        );
        // The secret value must appear NOWHERE in the serialized section.
        let json = serde_json::to_string(&section).unwrap();
        assert!(
            !json.contains("supersecret123"),
            "secret value leaked into env_contract: {json}"
        );
    }

    // ---- probe scope root (declared capture scope) ----

    /// Budget for the cwd-plumbing probes below.
    ///
    /// Generous ON PURPOSE. These tests assert the probe produced output rather
    /// than skipping when it did not, which is correct — but that assertion is
    /// only meaningful if a failure means "the probe is broken", not "the box
    /// was too busy to start a shell in three seconds". The capture budget is a
    /// production latency choice; borrowing it here made the pair flaky under
    /// parallel load. Long enough that only a genuinely missing or wedged shell
    /// trips it; short enough that a wedged one still fails the run promptly.
    const TEST_PROBE_BUDGET: Duration = Duration::from_secs(60);

    /// Spawn a shell that prints its own cwd, through `version_of`'s plumbing.
    /// `version_of` returns the first stdout line, so `pwd` / `cd` round-trips.
    fn cwd_probe(cwd: Option<&Path>) -> Option<String> {
        #[cfg(windows)]
        let (cmd, args) = ("cmd", ["/c", "cd"]);
        #[cfg(not(windows))]
        let (cmd, args) = ("sh", ["-c", "pwd"]);
        version_of_within(cmd, &args, cwd, TEST_PROBE_BUDGET).into_version()
    }

    /// The whole distinction, at the source: a probe that CANNOT run is
    /// [`ProbeOutcome::Failed`], a probe that runs too long is
    /// [`ProbeOutcome::TimedOut`]. Collapsing them (as the old `Option` return
    /// did) is what let a busy box read as a box missing its toolchain.
    #[test]
    fn probe_outcome_separates_a_missing_tool_from_a_slow_one() {
        // Spawn failure — no such executable anywhere on PATH.
        assert_eq!(
            version_of_within(
                "qontinui_no_such_binary_probe_test",
                &["--version"],
                None,
                TEST_PROBE_BUDGET,
            ),
            ProbeOutcome::Failed,
            "a tool that cannot be spawned must stay FAILED (= genuinely absent)"
        );

        // Non-zero exit — the tool ran and said no.
        #[cfg(windows)]
        let (cmd, args) = ("cmd", ["/c", "exit 3"]);
        #[cfg(not(windows))]
        let (cmd, args) = ("sh", ["-c", "exit 3"]);
        assert_eq!(
            version_of_within(cmd, &args, None, TEST_PROBE_BUDGET),
            ProbeOutcome::Failed,
            "a non-zero exit must stay FAILED, not become UNKNOWN"
        );

        // Over budget — the child was alive at the deadline and got killed.
        #[cfg(windows)]
        let (slow_cmd, slow_args) = ("cmd", ["/c", "ping -n 6 127.0.0.1 >nul"]);
        #[cfg(not(windows))]
        let (slow_cmd, slow_args) = ("sh", ["-c", "sleep 5"]);
        assert_eq!(
            version_of_within(slow_cmd, &slow_args, None, Duration::from_millis(300)),
            ProbeOutcome::TimedOut,
            "a probe killed at its deadline must be TIMED OUT, never FAILED"
        );

        // And a healthy probe still measures.
        #[cfg(windows)]
        let (ok_cmd, ok_args) = ("cmd", ["/c", "echo 1.2.3"]);
        #[cfg(not(windows))]
        let (ok_cmd, ok_args) = ("sh", ["-c", "echo 1.2.3"]);
        assert_eq!(
            version_of_within(ok_cmd, &ok_args, None, TEST_PROBE_BUDGET),
            ProbeOutcome::Measured("1.2.3".to_string()),
        );
    }

    /// `into_version` is the collapse the APPLY's re-probe uses — it must lose
    /// the distinction on purpose, and only there.
    #[test]
    fn probe_outcome_into_version_collapses_both_failure_arms() {
        assert_eq!(
            ProbeOutcome::Measured("1.82.0".to_string()).into_version(),
            Some("1.82.0".to_string())
        );
        assert_eq!(ProbeOutcome::TimedOut.into_version(), None);
        assert_eq!(ProbeOutcome::Failed.into_version(), None);
    }

    /// The capture budget is a PRODUCTION latency choice and this branch does
    /// not move it — only the representation of exceeding it changed. Pinned so
    /// a future "just make it bigger" cannot land unnoticed: capture runs on a
    /// periodic loop against three tools — an interval an operator can set as
    /// low as 60s — so a wedged shim must cost seconds.
    #[test]
    fn capture_probe_budget_is_unchanged_at_three_seconds() {
        assert_eq!(CAPTURE_PROBE_BUDGET, Duration::from_secs(3));
        assert!(
            TEST_PROBE_BUDGET > CAPTURE_PROBE_BUDGET,
            "the generous TEST budget must never be the one the capture path uses"
        );
        // The retry does not relax the first budget — it composes with it, and
        // the COMPOSITION is what each tick actually pays. Pinned as a ceiling
        // on the whole section: at most one retry per key, over the keys
        // `APPLIABLE_TOOLS` owns. 39s is 65% of the 60s interval floor, which is
        // why this ceiling is pinned at all and why the caller runs it on the
        // blocking pool rather than a runtime worker.
        let worst_case = (CAPTURE_PROBE_BUDGET + CAPTURE_PROBE_RETRY_BUDGET)
            * u32::try_from(super::super::apply_versions::APPLIABLE_TOOLS.len()).unwrap();
        assert!(
            worst_case <= Duration::from_secs(60),
            "a whole `versions` capture must stay seconds, not minutes; got {worst_case:?}"
        );
    }

    /// Every key reported unmeasured is genuinely ABSENT from the section, and
    /// the section keeps its string-only value contract — the two halves can
    /// never contradict each other.
    ///
    /// Constructed SYNTHETICALLY, from the one function that writes both halves.
    /// The previous form called `collect_versions()` and looped over
    /// `capture.unknown_keys`, which is empty on any healthy box: the loop body
    /// never ran, so the test asserted nothing about the feature while still
    /// spawning three real subprocesses at the PRODUCTION budget — exactly what
    /// `version_of_within`'s own doc says tests must not do. A test that passes
    /// green without exercising its feature is worse than no test.
    #[test]
    fn a_probe_outcome_lands_in_the_section_or_the_unknown_set_but_never_both() {
        let mut section = Section::new();
        let mut unknown = BTreeSet::new();

        assert!(
            !record_probe_outcome(
                &mut section,
                &mut unknown,
                "node",
                ProbeOutcome::Measured("v22.1.0".to_string())
            ),
            "a measured probe is not unmeasured"
        );
        assert!(
            record_probe_outcome(&mut section, &mut unknown, "rustc", ProbeOutcome::TimedOut),
            "a timed-out probe IS the unmeasured case"
        );
        assert!(
            !record_probe_outcome(&mut section, &mut unknown, "python", ProbeOutcome::Failed),
            "a failed probe is genuinely absent, not unmeasured"
        );

        // Measured → section only.
        assert_eq!(section.get("node").and_then(Value::as_str), Some("v22.1.0"));
        assert!(!unknown.contains("node"));
        // Timed out → unknown set only. THE invariant every consumer leans on:
        // an unmeasured key diffs as `Missing`, and `compute_plan` re-derives
        // that from the section rather than trusting the set.
        assert!(unknown.contains("rustc"));
        assert!(!section.contains_key("rustc"));
        // Failed → neither, so it still classifies as missing and stays
        // installable.
        assert!(!unknown.contains("python"));
        assert!(!section.contains_key("python"));

        assert!(
            section.values().all(Value::is_string),
            "envelope contract: every section value is a string"
        );
        assert!(
            unknown.iter().all(|k| !section.contains_key(k)),
            "no key may be reported unmeasured while carrying a value"
        );
    }

    /// A shim that writes more than a pipe buffer before exiting must classify
    /// on its EXIT, not on the clock. Reading the pipes only after `try_wait`
    /// saw an exit deadlocked against exactly this: the child blocks in `write`,
    /// never exits, and the probe reports "we could not measure this box's
    /// toolchain" about a tool that answered at length.
    #[test]
    fn a_chatty_probe_is_measured_not_timed_out() {
        // ~40 KB of banner on stdout — an order of magnitude past the ~4 KB
        // Windows pipe buffer — with the version line FIRST, the way a real
        // shim's `--version` output starts.
        #[cfg(windows)]
        let (cmd, args) = (
            "cmd",
            [
                "/c",
                "echo 1.2.3 & for /L %i in (1,1,900) do @echo \
                 xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            ],
        );
        #[cfg(not(windows))]
        let (cmd, args) = (
            "sh",
            [
                "-c",
                "echo 1.2.3; i=0; while [ $i -lt 900 ]; do echo \
                 xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; i=$((i+1)); done",
            ],
        );
        assert_eq!(
            version_of_within(cmd, &args, None, TEST_PROBE_BUDGET),
            ProbeOutcome::Measured("1.2.3".to_string()),
            "a chatty-but-healthy shim must be MEASURED — a blocked pipe is a deadlock, not a \
             slow tool"
        );
    }

    /// Build a [`FileShape`] for the classifier tests. Named fields at the call
    /// site would drown the one bit each case is about.
    fn shape(
        len: u64,
        reparse_tag: Option<u32>,
        is_reparse_point: bool,
        under_windows_apps: bool,
    ) -> FileShape {
        FileShape {
            is_dir: false,
            len,
            reparse_tag,
            is_reparse_point,
            under_windows_apps,
        }
    }

    /// THE regression: **a 0-byte file is not evidence of absence.** On NTFS a
    /// symlink is a 0-byte reparse point, so the old unconditional
    /// `md.len() == 0 → stub` arm condemned every symlinked exe — including
    /// every rustup proxy on this fleet (`~/.cargo/bin/rustc.exe` → `rustup.exe`,
    /// measured at 0 bytes). A timed-out probe on a busy box then read as
    /// "rustc is absent" and `env apply` would install over a working toolchain.
    ///
    /// Runs over synthetic shapes on purpose: an App Execution Alias cannot be
    /// forged in a test at all, and a symlink needs privileges this box may
    /// lack, so the SHAPES are what the classifier is pinned against.
    #[test]
    fn stub_verdict_condemns_the_alias_and_never_the_symlink() {
        // A symlink says nothing itself — follow it and judge the target.
        assert_eq!(
            stub_verdict(&shape(0, Some(IO_REPARSE_TAG_SYMLINK), true, false)),
            StubVerdict::FollowLink,
            "a 0-byte symlink is the rustup-proxy shape; condemning it installs over a live \
             toolchain"
        );
        assert_eq!(
            stub_verdict(&shape(0, Some(IO_REPARSE_TAG_MOUNT_POINT), true, false)),
            StubVerdict::FollowLink,
        );
        // …even under WindowsApps, where the old belt-and-braces arm fired on
        // any reparse point at all.
        assert_eq!(
            stub_verdict(&shape(0, Some(IO_REPARSE_TAG_SYMLINK), true, true)),
            StubVerdict::FollowLink,
        );

        // The App Execution Alias placeholder — the tag IS the positive fact.
        assert_eq!(
            stub_verdict(&shape(0, Some(IO_REPARSE_TAG_APPEXECLINK), true, true)),
            StubVerdict::Stub,
        );

        // A plain 0-byte file is NOT a stub. It cannot be `CreateProcess`d
        // either, so it fails at SPAWN and is reported `Failed` there — this
        // check has nothing to add, and guessing here is what broke rustc.
        assert_eq!(
            stub_verdict(&shape(0, None, false, false)),
            StubVerdict::NotStub
        );
        assert_eq!(
            stub_verdict(&shape(0, None, false, true)),
            StubVerdict::NotStub,
            "0 bytes under WindowsApps is not enough either: this box holds 34 WORKING 0-byte \
             aliases there (wsl.exe, winget.exe, wt.exe, bash.exe)"
        );

        // An ordinary binary, and a directory.
        assert_eq!(
            stub_verdict(&shape(4096, None, false, false)),
            StubVerdict::NotStub
        );
        assert_eq!(
            stub_verdict(&FileShape {
                is_dir: true,
                ..shape(0, Some(IO_REPARSE_TAG_APPEXECLINK), true, true)
            }),
            StubVerdict::NotStub,
        );
    }

    /// The tagless fallback exists for a failed tag read, and must stay narrow
    /// enough that only the alias shape can land in it.
    #[test]
    fn stub_verdict_fallback_needs_reparse_and_zero_bytes_and_windowsapps() {
        // All three: the alias, seen through a tag read that failed.
        assert_eq!(stub_verdict(&shape(0, None, true, true)), StubVerdict::Stub);
        // Drop any one of them and the verdict is NOT a negative.
        assert_eq!(
            stub_verdict(&shape(0, None, true, false)),
            StubVerdict::NotStub
        );
        assert_eq!(
            stub_verdict(&shape(12, None, true, true)),
            StubVerdict::NotStub
        );
        assert_eq!(
            stub_verdict(&shape(0, None, false, true)),
            StubVerdict::NotStub
        );
    }

    /// The end-to-end shape the regression was found on: a 0-byte SYMLINK whose
    /// target is a real file must never be classified a stub.
    ///
    /// Creating a symlink on Windows needs Developer Mode or admin. If that
    /// fails the test says so LOUDLY and explains what went uncovered rather
    /// than printing the same `ok` as a real pass — the classifier itself is
    /// covered unconditionally by the two tests above, which is why a skip here
    /// is tolerable at all.
    #[test]
    fn a_symlink_to_a_real_binary_is_never_a_stub() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("rustup.exe");
        std::fs::write(&real, b"MZ not really a binary but not empty either").unwrap();
        let link = dir.path().join("rustc.exe");

        // Relative target, on purpose: that is what rustup writes.
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file("rustup.exe", &link);
        #[cfg(not(windows))]
        let made = std::os::unix::fs::symlink("rustup.exe", &link);

        if let Err(e) = made {
            eprintln!(
                "\n!! SKIPPED a_symlink_to_a_real_binary_is_never_a_stub: could not create a \
                 symlink here ({e}).\n!! On Windows this needs Developer Mode or an elevated \
                 shell. UNCOVERED by this run: that `is_non_executable_stub` FOLLOWS a real \
                 on-disk 0-byte symlink to its target.\n!! The classifier itself IS covered — see \
                 stub_verdict_condemns_the_alias_and_never_the_symlink.\n"
            );
            return;
        }

        // The precondition that makes this the real shape: on NTFS the LINK
        // itself reports 0 bytes, which is exactly what the old check condemned.
        //
        // It is a WINDOWS fact, not a universal one: a POSIX symlink's
        // `symlink_metadata().len()` is the length of the stored target string
        // (10 here, for `rustup.exe`), so asserting 0 unconditionally fails on
        // Linux and says nothing about the classifier. What both platforms DO
        // share is that the link is a link — `file_shape` maps that to
        // `FollowLink` on either OS — so that is what is asserted off Windows,
        // and the behavioural assertion below stays common to both.
        let link_md = std::fs::symlink_metadata(&link).unwrap();
        #[cfg(windows)]
        assert_eq!(
            link_md.len(),
            0,
            "precondition: on NTFS a symlink is a 0-byte reparse point"
        );
        #[cfg(not(windows))]
        assert!(
            link_md.file_type().is_symlink(),
            "precondition: the link must be a symlink"
        );
        assert!(
            !is_non_executable_stub(&link),
            "a rustup-style 0-byte symlink to a real binary must NOT be a stub — classifying it \
             one is what made `env apply` reinstall a working toolchain"
        );
    }

    /// A directory and a path that does not exist at all must both fall through
    /// to the retry's verdict, not be declared absent by the stub check.
    #[test]
    fn the_stub_check_declares_nothing_about_what_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_non_executable_stub(dir.path()));
        assert!(!is_non_executable_stub(&dir.path().join("nope.exe")));

        // A real binary is NOT a stub, so a slow one keeps its unknown verdict.
        let real = dir.path().join("rustc.exe");
        std::fs::write(&real, b"MZ not really a binary but not empty either").unwrap();
        assert!(!is_non_executable_stub(&real));

        // And a plain 0-byte file — the shape the old check condemned — is no
        // longer a negative verdict on its own.
        let empty = dir.path().join("python.exe");
        std::fs::write(&empty, b"").unwrap();
        assert!(!is_non_executable_stub(&empty));
    }

    /// The stub check is only reachable if the binary can be FOUND, so
    /// resolution has to work on the two shapes a probe command actually takes.
    #[test]
    fn resolve_executable_finds_a_path_and_refuses_a_name_that_is_not_there() {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("python.exe");
        std::fs::write(&stub, b"").unwrap();

        // Already a path: taken as given, existence still checked.
        assert_eq!(resolve_executable(&stub.to_string_lossy()), Some(stub));
        assert_eq!(
            resolve_executable(&dir.path().join("absent.exe").to_string_lossy()),
            None
        );

        // A bare name nothing on PATH provides resolves to nothing — which is
        // the fall-through that must leave the verdict to the retry rather than
        // declaring the tool absent.
        assert_eq!(
            resolve_executable("qontinui_no_such_binary_probe_test"),
            None
        );

        // …and the shell every platform ships DOES resolve, so a `None` above
        // means "not there", not "resolution is broken".
        let shell = if cfg!(windows) { "cmd" } else { "sh" };
        assert!(
            resolve_executable(shell).is_some(),
            "PATH resolution itself must work, or the stub check is dead code"
        );
    }

    /// Resolution must answer the question `Command::spawn` answers, because the
    /// file it returns is the one the stub check condemns. Every divergence here
    /// means inspecting a file that never ran.
    ///
    /// Windows-only: all three divergences are Windows loader rules (std appends
    /// `.exe` and consults no `PATHEXT`; the running exe's directory is searched
    /// first; an extensionless file is never executed).
    #[cfg(windows)]
    #[test]
    fn resolve_executable_mirrors_what_spawn_would_run() {
        let _env_lock = env_lock();
        let dir = tempfile::tempdir().unwrap();
        let early = dir.path().join("early");
        let late = dir.path().join("late");
        std::fs::create_dir_all(&early).unwrap();
        std::fs::create_dir_all(&late).unwrap();

        // The Git-for-Windows shape: an EXTENSIONLESS `python` ahead of the real
        // `python.exe` on PATH. std would never run the former.
        let name = "qontinui_resolve_probe_tool";
        std::fs::write(early.join(name), b"#!/bin/sh\n").unwrap();
        let real = late.join(format!("{name}.exe"));
        std::fs::write(&real, b"MZ").unwrap();

        let prior = std::env::var_os("PATH");
        // Leading, doubled and trailing separators — `split_paths` yields an
        // EMPTY PathBuf for each, and `dir.join(name)` on one produces a
        // RELATIVE path resolved against the process cwd.
        std::env::set_var("PATH", format!(";{};;{};", early.display(), late.display()));
        let resolved = resolve_executable(name);
        if let Some(p) = prior {
            std::env::set_var("PATH", p);
        }

        let resolved = resolved.expect("the .exe on PATH must resolve");
        assert_eq!(
            resolved, real,
            "the extensionless file was returned though `spawn` would never run it"
        );
        assert!(
            resolved.is_absolute(),
            "an empty PATH entry must never yield a cwd-relative path: {}",
            resolved.display()
        );
    }

    /// `PATHEXT` is broader than what std will execute: a `.cmd` / `.bat` /
    /// `.com` on PATH is NOT something `Command::spawn` can run, so returning
    /// one pointed the stub check at a file the probe never touched.
    #[cfg(windows)]
    #[test]
    fn resolve_executable_refuses_extensions_spawn_cannot_run() {
        let _env_lock = env_lock();
        let dir = tempfile::tempdir().unwrap();
        let name = "qontinui_resolve_probe_batch";
        std::fs::write(dir.path().join(format!("{name}.cmd")), b"@echo off\n").unwrap();
        std::fs::write(dir.path().join(format!("{name}.bat")), b"@echo off\n").unwrap();

        let prior = std::env::var_os("PATH");
        std::env::set_var("PATH", format!("{}", dir.path().display()));
        let resolved = resolve_executable(name);
        if let Some(p) = prior {
            std::env::set_var("PATH", p);
        }

        assert_eq!(
            resolved, None,
            "a .cmd/.bat is not runnable by `Command::spawn`, so it must not be what the stub \
             check inspects"
        );
    }

    /// The confirmation ladder: a first timeout is a CANDIDATE, and a
    /// genuinely-slow-but-present tool that answers inside the longer budget is
    /// MEASURED, not unmeasured. Without the retry, every key on a loaded box
    /// that lost one race stayed unknown until some future capture got lucky.
    #[test]
    fn a_slow_tool_that_answers_on_the_retry_is_measured() {
        // Answers in ~1s: past a 200ms first budget, inside a 30s retry.
        #[cfg(windows)]
        let (cmd, args) = ("cmd", ["/c", "ping -n 2 127.0.0.1 >nul & echo 1.2.3"]);
        #[cfg(not(windows))]
        let (cmd, args) = ("sh", ["-c", "sleep 1; echo 1.2.3"]);

        assert_eq!(
            version_of_confirmed(
                cmd,
                &args,
                None,
                Duration::from_millis(200),
                TEST_PROBE_BUDGET,
            ),
            ProbeOutcome::Measured("1.2.3".to_string()),
            "the retry exists so a present-but-slow tool is not reported unmeasured"
        );
    }

    /// …and a tool that answers at NO budget still ends up unmeasured. The
    /// ladder narrows the unknown arm; it must not close it, because refusing to
    /// install over a version nobody read is the safer failure.
    ///
    /// The command is the SLEEPER ITSELF, not `cmd /c ping …`: the wrapped form
    /// made this test reproduce the very leak it sits beside — `Child::kill` is
    /// one process, so each run orphaned a `ping.exe` grandchild that kept both
    /// pipe write ends open and left the reader threads blocked forever.
    /// `ChildTreeGuard` reaps a tree now, but a test should not depend on the
    /// mechanism it is not testing.
    #[test]
    fn a_wedged_probe_survives_the_ladder_as_unmeasured() {
        #[cfg(windows)]
        let (cmd, args) = ("ping", ["-n", "30", "127.0.0.1"]);
        #[cfg(not(windows))]
        let (cmd, args) = ("sleep", ["30"]);

        assert_eq!(
            version_of_confirmed(
                cmd,
                &args,
                None,
                Duration::from_millis(200),
                Duration::from_millis(400),
            ),
            ProbeOutcome::TimedOut,
        );
    }

    /// The stub check runs LAST — after the confirming retry, never instead of
    /// it. A check that pre-empts the retry spends the one mechanism that
    /// rescues a slow-but-present tool nowhere, on exactly the boxes where the
    /// check is most likely to misjudge; that ordering is what let a rustup
    /// symlink be reported absent while the toolchain was current.
    ///
    /// Injected rather than real, because the shape that misjudges (an App
    /// Execution Alias) cannot be created by a test.
    #[test]
    fn the_stub_check_never_pre_empts_the_confirming_retry() {
        // Answers in ~1s: past the 200ms first budget, inside the retry.
        #[cfg(windows)]
        let (cmd, args) = ("cmd", ["/c", "ping -n 2 127.0.0.1 >nul & echo 1.2.3"]);
        #[cfg(not(windows))]
        let (cmd, args) = ("sh", ["-c", "sleep 1; echo 1.2.3"]);

        // A stub check that condemns EVERYTHING. If it ran before the retry the
        // outcome would be `Failed` — i.e. "you do not have this tool".
        assert_eq!(
            version_of_confirmed_with(
                cmd,
                &args,
                None,
                Duration::from_millis(200),
                TEST_PROBE_BUDGET,
                &|_| true,
            ),
            ProbeOutcome::Measured("1.2.3".to_string()),
            "the confirming retry must be spent BEFORE any negative verdict"
        );

        // …and the check is still live: a tool that answers at no budget, whose
        // binary proves itself a stub, is a definite negative.
        #[cfg(windows)]
        let (wedged, wedged_args) = ("cmd", ["/c", "ping -n 30 127.0.0.1 >nul"]);
        #[cfg(not(windows))]
        let (wedged, wedged_args) = ("sh", ["-c", "sleep 30"]);
        assert_eq!(
            version_of_confirmed_with(
                wedged,
                &wedged_args,
                None,
                Duration::from_millis(200),
                Duration::from_millis(400),
                &|_| true,
            ),
            ProbeOutcome::Failed,
            "the stub check must still be able to condemn — it is only later, not gone"
        );
    }

    /// Ends the background `sleep 300` whose pid is in this file, on drop.
    ///
    /// The command line is checked first, so a pid that has been reused is left
    /// alone. With no pidfile, or no `ps`, nothing is signalled and the sleeper
    /// ends by itself.
    #[cfg(not(windows))]
    struct SleeperReaper(std::path::PathBuf);

    #[cfg(not(windows))]
    impl Drop for SleeperReaper {
        fn drop(&mut self) {
            let Ok(text) = std::fs::read_to_string(&self.0) else {
                return;
            };
            let pid = text.trim();
            if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
                return;
            }
            let args = std::process::Command::new("ps")
                .args(["-o", "args=", "-p", pid])
                .output();
            if args.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "sleep 300") {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", pid])
                    .status();
            }
        }
    }

    /// A child that EXITS while a grandchild still holds the pipe write ends
    /// must not hang the capture.
    ///
    /// This is the shape a shim leaves behind — `rustc.exe` is a rustup proxy
    /// that spawns the real toolchain, and a corepack/volta background update
    /// check outlives its parent by design. The exit path used to `join()` both
    /// reader threads with NO timeout: the pipes never EOF, `collect_versions`
    /// blocks forever, and the capture loop — `MissedTickBehavior::Skip` on a
    /// task that never returns — stops advancing at all. Every budget in this
    /// module is bypassed by that one unbounded join.
    #[test]
    fn a_grandchild_holding_the_pipe_cannot_hang_the_exit_path() {
        // The parent prints its version and exits IMMEDIATELY; the background
        // child inherits both pipes and sits on them for 300 s, far past the
        // bound below. That gap is what separates a wait on the grandchild from
        // a shell that a starved box was slow to run.
        #[cfg(windows)]
        let (cmd, args) = ("cmd", ["/c", "echo 1.2.3 & start /b ping -n 300 127.0.0.1"]);
        #[cfg(not(windows))]
        let dir = tempfile::tempdir().unwrap();
        // Declared after `dir`, so it drops while the pidfile still exists. On
        // Windows the probe's own `ChildTreeGuard` normally ends the grandchild;
        // one that starts before the guard attaches ends by itself after 300 s.
        #[cfg(not(windows))]
        let reaper = SleeperReaper(dir.path().join("sleeper.pid"));
        #[cfg(not(windows))]
        let script = format!(
            "echo 1.2.3; sleep 300 & echo $! > '{0}.tmp'; mv '{0}.tmp' '{0}'",
            reaper.0.display()
        );
        #[cfg(not(windows))]
        let (cmd, args) = ("sh", ["-c", script.as_str()]);

        // The probe may spend its whole budget waiting for the shell to exit,
        // and then the grace; the rest is slack for a loaded box.
        let bound = TEST_PROBE_BUDGET + READER_DRAIN_GRACE + Duration::from_secs(30);
        assert!(
            bound < Duration::from_secs(240),
            "the bound ({bound:?}) must stay well under the grandchild's 300 s life, or this \
             test cannot tell a wait on the grandchild from a slow box"
        );

        let started = std::time::Instant::now();
        let outcome = version_of_within(cmd, &args, None, TEST_PROBE_BUDGET);
        let elapsed = started.elapsed();

        assert!(
            elapsed < bound,
            "the exit path must be BOUNDED; took {elapsed:?}, so it waited on the grandchild"
        );
        assert_eq!(
            outcome,
            ProbeOutcome::Measured("1.2.3".to_string()),
            "the tool ANSWERED — a grandchild sitting on the pipe must not lose that (took \
             {elapsed:?}; `TimedOut` at about {TEST_PROBE_BUDGET:?} means the shell itself did \
             not exit in time: a starved box, not a hang in the exit path)"
        );
        // …and it must have BEEN the blocked case. If the background child did
        // not actually inherit the pipes, the readers hit EOF immediately, this
        // returns in milliseconds, and the test passes while testing nothing —
        // which is worse than not having it. Measured at 2.3s here, i.e. the
        // full grace, which is only spent when a reader never sees EOF.
        assert!(
            elapsed >= READER_DRAIN_GRACE,
            "the grandchild did not hold the pipes open, so the bounded wait was never \
             exercised (took {elapsed:?}); this test is not testing what it claims"
        );
    }

    /// Only the first line is ever used, so each pipe keeps a bounded prefix —
    /// but it must keep READING past that prefix. A cap that stopped reading
    /// would re-create the deadlock the concurrent drain exists to break, for
    /// any tool that prints more than the cap.
    #[test]
    fn output_past_the_keep_cap_is_drained_not_deadlocked() {
        // ~200 KB, three times the keep cap, with the version line FIRST.
        #[cfg(windows)]
        let (cmd, args) = (
            "cmd",
            [
                "/c",
                "echo 1.2.3 & for /L %i in (1,1,4000) do @echo \
                 xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            ],
        );
        #[cfg(not(windows))]
        let (cmd, args) = (
            "sh",
            [
                "-c",
                "echo 1.2.3; i=0; while [ $i -lt 4000 ]; do echo \
                 xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; i=$((i+1)); done",
            ],
        );
        assert_eq!(
            version_of_within(cmd, &args, None, TEST_PROBE_BUDGET),
            ProbeOutcome::Measured("1.2.3".to_string()),
            "a tool that prints more than the keep cap must still be MEASURED"
        );
    }

    /// A key that is unmeasured on EVERY pass of the capture loop is
    /// otherwise reported-and-never-acted-on with nothing to distinguish it from
    /// a one-off. The streak escalates the warn — and deliberately never decays
    /// to `Failed`, which would install over a version nobody read on a timer.
    #[test]
    fn a_persistent_unknown_escalates_its_warning() {
        let transient = unknown_streak_message("rustc", 1, 900);
        assert!(transient.contains("consecutive unmeasured captures: 1"));
        assert!(!transient.contains("WEDGED"));

        let wedged = unknown_streak_message("rustc", UNKNOWN_STREAK_ALARM, 900);
        assert!(
            wedged.contains("CONSECUTIVE CAPTURES"),
            "a perpetually-unknown key must read differently from a one-off: {wedged}"
        );
        assert!(wedged.contains("WEDGED"));
        // It names an operator action, not just a fact.
        assert!(wedged.contains("rustc --version"));
        // And it never promises to start treating the key as absent.
        assert!(wedged.contains("will NOT start treating it as absent"));
    }

    /// The elapsed time in that warn must be the runner's REAL one. It was
    /// `streak * 15` minutes: wrong at the default (four captures span three
    /// intervals = 45 minutes, not 60) and wildly wrong at the configurable 60s
    /// floor, where it told an operator "~60 minutes" about ~3 minutes. This is
    /// a WARN whose entire purpose is "this has been broken long enough to act
    /// on"; a fabricated duration is the one thing it must not carry.
    #[test]
    fn the_wedged_warning_carries_the_real_capture_interval() {
        let default_interval = unknown_streak_message("rustc", 4, 900);
        assert!(
            default_interval.contains("~45 minutes"),
            "4 captures span 3 intervals of 900s: {default_interval}"
        );
        assert!(
            !default_interval.contains("~60 minutes"),
            "the old hardcoded `streak * 15` reading must be gone: {default_interval}"
        );

        let at_the_floor = unknown_streak_message("rustc", 4, 60);
        assert!(
            at_the_floor.contains("~3 minutes") && at_the_floor.contains("60s capture interval"),
            "at the interval floor the same streak is minutes, not an hour: {at_the_floor}"
        );
    }

    /// A poisoned counter must not disable the escalation FOREVER. A `Mutex`
    /// stays poisoned for the process lifetime, so the old `Err` arm returning
    /// `1` meant a genuinely wedged probe could never reach its alarm wording
    /// again — the counter is recovered instead.
    #[test]
    fn a_poisoned_streak_counter_still_counts() {
        let key = "qontinui_streak_poison_test_key";
        clear_unknown_streak(key);

        // Poison the lock from a panicking thread.
        let _ = std::thread::spawn(|| {
            let _guard = UNKNOWN_STREAKS.lock().unwrap();
            panic!("poison the streak counter");
        })
        .join();
        assert!(
            UNKNOWN_STREAKS.is_poisoned(),
            "precondition: lock is poisoned"
        );

        assert_eq!(record_unknown_streak(key), 1);
        assert_eq!(
            record_unknown_streak(key),
            2,
            "a poisoned counter that degrades to 1 can never escalate again"
        );
        clear_unknown_streak(key);
        assert_eq!(
            record_unknown_streak(key),
            1,
            "clear must work through poison too"
        );
        clear_unknown_streak(key);
    }

    /// The streak counts CONSECUTIVE captures: any definite outcome — measured
    /// or failed — resets it, so a key that flaps never accumulates its way to
    /// the wedged wording.
    #[test]
    fn a_definite_outcome_resets_the_unknown_streak() {
        // A key of its own, so parallel tests cannot collide on the process
        // -global counter.
        let key = "qontinui_streak_probe_test_key";
        clear_unknown_streak(key);
        assert_eq!(record_unknown_streak(key), 1);
        assert_eq!(record_unknown_streak(key), 2);
        clear_unknown_streak(key);
        assert_eq!(
            record_unknown_streak(key),
            1,
            "a measured or failed capture must end the streak, not extend it"
        );
        clear_unknown_streak(key);
    }

    /// The load-bearing property: the probe runs in the directory it is GIVEN,
    /// not the one the runner process happens to be sitting in. Without this,
    /// `node`/`python`/`rustc` are a function of how the runner was launched and
    /// the drift oracle they feed compares unlike with unlike.
    #[test]
    fn version_of_runs_in_the_supplied_scope_root() {
        let dir = tempfile::tempdir().unwrap();
        // Distinctive component: Windows may report an 8.3-shortened or
        // case-differing prefix, so assert on the leaf rather than equality.
        let scoped = dir.path().join("qontinui_scope_probe_marker");
        std::fs::create_dir_all(&scoped).unwrap();

        // Deliberately NOT a silent skip on `None`. Every platform this builds on
        // ships the shell used here (`cmd` on Windows, `sh` elsewhere), so a
        // `None` means the probe plumbing is broken — and a test that quietly
        // returns instead would report the same "ok" as a real pass.
        let out = cwd_probe(Some(&scoped)).expect("cwd probe produced no output — shell missing?");
        assert!(
            out.to_lowercase().contains("qontinui_scope_probe_marker"),
            "probe did not run in the supplied scope root; reported cwd: {out}"
        );
    }

    /// Two probes with DIFFERENT scope roots must report different cwds — the
    /// direct expression of "capture is scope-determined". A probe that ignored
    /// its cwd argument would pass the test above by accident if the process
    /// already sat in the right place; this one cannot be passed that way.
    #[test]
    fn version_of_scope_root_actually_varies_the_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("scope_a");
        let b = dir.path().join("scope_b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();

        let out_a = cwd_probe(Some(&a)).expect("cwd probe (a) produced no output");
        let out_b = cwd_probe(Some(&b)).expect("cwd probe (b) produced no output");
        assert_ne!(
            out_a.to_lowercase(),
            out_b.to_lowercase(),
            "probe reported the same cwd for two different scope roots"
        );
        assert!(out_a.to_lowercase().ends_with("scope_a"), "got {out_a}");
        assert!(out_b.to_lowercase().ends_with("scope_b"), "got {out_b}");
    }

    /// A configured scope root that does not exist must FALL THROUGH to the home
    /// directory, not be returned and not abort the capture. The collectors are
    /// fail-open: a stale config entry must never silently zero the `versions`
    /// section, which is what returning a nonexistent cwd would do (every spawn
    /// would fail and every observed key would go missing).
    #[test]
    fn probe_scope_root_falls_through_when_configured_path_is_missing() {
        // The fixture IS the home: `HOME`, `USERPROFILE` and `QONTINUI_HOME`
        // all point at `amb.dir()`, so `EnvAgentConfig::path()` resolves there
        // and the fallback below lands there too.
        let amb = crate::test_env::isolated_ambient();
        // Enrolled config naming a scope root that is not there.
        let missing = amb.dir().join("definitely_not_created");
        std::fs::write(
            amb.dir().join("env-agent.json"),
            serde_json::json!({
                "backend_url": "http://localhost:8000",
                "machine_id": "m",
                "environment_id": "e",
                "scope_root": missing.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();

        let resolved = probe_scope_root();
        let resolved = resolved.expect("should fall back to home, not return None");
        assert_ne!(
            resolved, missing,
            "returned a nonexistent configured scope root"
        );
        assert!(resolved.is_dir(), "fallback must be a real directory");
    }

    /// An absolute, existing configured root is honoured verbatim and reports no
    /// rejection — the baseline the reject cases below are measured against.
    #[test]
    fn resolve_probe_scope_honours_absolute_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let scope = resolve_probe_scope(Some(&dir.path().to_string_lossy()));
        assert_eq!(scope.root.as_deref(), Some(dir.path()));
        assert!(scope.rejected.is_none(), "got {:?}", scope.rejected);
    }

    /// A RELATIVE configured root must be rejected, not resolved.
    ///
    /// This is the hole the absolute-path check closes: `is_dir()` on a relative
    /// path is evaluated against the runner's cwd, and handing that same relative
    /// path to `current_dir()` resolves it against the spawned child's inherited
    /// cwd — so a relative `scope_root` makes the probe launch-dependent again,
    /// which is precisely the defect the declared capture scope exists to remove.
    /// It has to be caught by SHAPE, because on the box where the operator typed
    /// it the path very often does resolve, and the capture then looks correct.
    #[test]
    fn resolve_probe_scope_rejects_a_relative_configured_root() {
        // `src` exists relative to the package root the tests run in, so the
        // rejection here is decided by SHAPE (relative), not by the directory
        // being absent — which is the distinction that matters: a relative path
        // that resolves is the dangerous case, not the harmless one.
        let scope = resolve_probe_scope(Some("src"));
        assert_eq!(
            scope.rejected,
            Some(ScopeRootRejection::Relative),
            "a relative scope root must be rejected as relative"
        );
        assert_ne!(
            scope.root.as_deref(),
            Some(Path::new("src")),
            "the relative path must not be used as the probe cwd"
        );
    }

    /// A blank value is indistinguishable from unset and must not be treated as
    /// a path (`PathBuf::from("")` is neither absolute nor a directory, so it
    /// would otherwise be misreported as `NotADirectory`).
    #[test]
    fn resolve_probe_scope_rejects_blank_as_blank() {
        assert_eq!(
            resolve_probe_scope(Some("   ")).rejected,
            Some(ScopeRootRejection::Blank)
        );
    }

    /// An absolute path that is a FILE, not a directory, must fall through the
    /// same way a missing one does — a file cwd fails every spawn.
    #[test]
    fn resolve_probe_scope_rejects_an_absolute_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not_a_dir");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(
            resolve_probe_scope(Some(&file.to_string_lossy())).rejected,
            Some(ScopeRootRejection::NotADirectory)
        );
    }

    /// No configured value is the common case and is NOT a rejection — only a
    /// dropped declaration is, since that is the case an operator needs told.
    #[test]
    fn resolve_probe_scope_reports_no_rejection_when_unconfigured() {
        assert!(resolve_probe_scope(None).rejected.is_none());
    }

    /// Secret-safety: a password-bearing DSN in the profile never leaks the
    /// password through the services-section URL sanitizer.
    #[test]
    fn secret_safety_dsn_password_never_leaks_via_sanitizer() {
        let sanitized = sanitize_url("postgres://u:pw@h:5432/db").unwrap();
        assert!(!sanitized.contains("pw"), "password leaked: {sanitized}");
        assert!(!sanitized.contains("u@"), "userinfo leaked: {sanitized}");
    }

    // ---- claude_accounts collector ----

    /// Write `claude-accounts.json` under `<root>/com.qontinui.runner/`.
    fn write_roster(runner_dir: &Path, json: &str) {
        std::fs::create_dir_all(runner_dir).unwrap();
        std::fs::write(runner_dir.join("claude-accounts.json"), json).unwrap();
    }

    /// Secret-safety: an OAuth-token-bearing `.credentials.json` must never be
    /// opened — only its EXISTENCE is reported. The token bytes (and any file
    /// contents) must appear NOWHERE in the serialized section.
    #[test]
    fn secret_safety_claude_accounts_never_leaks_token() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let runner = root.join("com.qontinui.runner");

        let acct = root.join(".claude-secretacct");
        std::fs::create_dir_all(&acct).unwrap();
        let token = "sk-ant-oauth-SUPERSECRET-TOKEN-VALUE";
        std::fs::write(
            acct.join(".credentials.json"),
            format!("{{\"access_token\":\"{token}\"}}"),
        )
        .unwrap();

        write_roster(
            &runner,
            &format!(
                "{{\"claude_config_dirs\":[{:?}],\"account_selection_mode\":\"least_usage\"}}",
                acct.to_string_lossy()
            ),
        );

        let section = collect_claude_accounts_from(root, None, None).expect("section present");
        let json = serde_json::to_string(&section).unwrap();

        assert_eq!(
            section.get("auth_secretacct").and_then(|v| v.as_str()),
            Some("present"),
            "credential existence must be reported: {json}"
        );
        assert!(json.contains("present"), "presence marker missing: {json}");
        assert!(!json.contains(token), "OAuth token leaked: {json}");
        assert!(
            !json.contains("access_token"),
            "credential file contents leaked: {json}"
        );
    }

    /// An account holding ONLY a long-lived `claude setup-token` token (no
    /// `.credentials.json`) is logged in, so it reports `present` — and the
    /// token value appears nowhere in the section. A placeholder that is not a
    /// Claude OAuth token still reports `absent`.
    #[test]
    fn secret_safety_claude_accounts_long_lived_token_is_present_and_never_leaks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let runner = root.join("com.qontinui.runner");

        let token = "sk-ant-oat01-SUPERSECRET-LONG-LIVED";
        let tok_acct = root.join(".claude-tokenacct");
        std::fs::create_dir_all(&tok_acct).unwrap();
        std::fs::write(
            tok_acct.join("settings.json"),
            format!("{{\"env\":{{\"CLAUDE_CODE_OAUTH_TOKEN\":\"{token}\"}}}}"),
        )
        .unwrap();
        let placeholder_acct = root.join(".claude-placeholder");
        std::fs::create_dir_all(&placeholder_acct).unwrap();
        std::fs::write(
            placeholder_acct.join("settings.json"),
            "{\"env\":{\"CLAUDE_CODE_OAUTH_TOKEN\":\"REPLACE_ME\"}}",
        )
        .unwrap();

        write_roster(
            &runner,
            &format!(
                "{{\"claude_config_dirs\":[{:?},{:?}]}}",
                tok_acct.to_string_lossy(),
                placeholder_acct.to_string_lossy()
            ),
        );

        let section = collect_claude_accounts_from(root, None, None).expect("section present");
        let json = serde_json::to_string(&section).unwrap();

        assert_eq!(
            section.get("auth_tokenacct").and_then(|v| v.as_str()),
            Some("present"),
            "a token-only account is logged in: {json}"
        );
        assert_eq!(
            section.get("auth_placeholder").and_then(|v| v.as_str()),
            Some("absent"),
            "a placeholder is not a login: {json}"
        );
        assert!(!json.contains(token), "long-lived token leaked: {json}");
        assert!(!json.contains("sk-ant-oat"), "token prefix leaked: {json}");
    }

    /// Behavior: sorted stripped names, correct mode, auth presence reflects the
    /// credential file, and `None` when neither the file nor any dir exists.
    #[test]
    fn claude_accounts_reflects_roster_and_auth_presence() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let runner = root.join("com.qontinui.runner");

        let gmail = root.join(".claude-gmail");
        let work = root.join(".claude-work");
        std::fs::create_dir_all(&gmail).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        // Credential present for gmail only.
        std::fs::write(gmail.join(".credentials.json"), "{}").unwrap();

        write_roster(
            &runner,
            &format!(
                // deliberately unsorted (work before gmail)
                "{{\"claude_config_dirs\":[{:?},{:?}],\"account_selection_mode\":\"manual\"}}",
                work.to_string_lossy(),
                gmail.to_string_lossy()
            ),
        );

        // The door says the fleet overrides the file's `manual`.
        let section =
            collect_claude_accounts_from(root, None, Some(("least_usage", "fleet"))).unwrap();
        assert_eq!(
            section.get("accounts").and_then(|v| v.as_str()),
            Some("gmail,work"),
            "names must be stripped + sorted"
        );
        assert_eq!(
            section.get("selection_mode").and_then(|v| v.as_str()),
            Some("least_usage"),
            "selection_mode is the EFFECTIVE mode, not the file value"
        );
        assert_eq!(
            section.get("selection_source").and_then(|v| v.as_str()),
            Some("fleet")
        );
        assert_eq!(
            section.get("local_selection_mode").and_then(|v| v.as_str()),
            Some("manual"),
            "the file value is reported under its own key"
        );

        // Before the door is published: only the local mode and an UNKNOWN
        // source — never the file value dressed up as the effective mode.
        let unpublished = collect_claude_accounts_from(root, None, None).unwrap();
        assert!(unpublished.get("selection_mode").is_none());
        assert_eq!(
            unpublished.get("selection_source").and_then(|v| v.as_str()),
            Some("unknown")
        );
        assert_eq!(
            unpublished
                .get("local_selection_mode")
                .and_then(|v| v.as_str()),
            Some("manual")
        );
        assert_eq!(
            section.get("auth_gmail").and_then(|v| v.as_str()),
            Some("present")
        );
        assert_eq!(
            section.get("auth_work").and_then(|v| v.as_str()),
            Some("absent")
        );

        // None when neither the accounts file nor any config dir is found.
        let empty = tempfile::tempdir().unwrap();
        assert!(collect_claude_accounts_from(empty.path(), None, None).is_none());
    }

    /// Vet caveat: with no `claude-accounts.json`, the mode must be read from
    /// the NESTED `ai.claude_cli.account_selection_mode` in `settings.json`. A
    /// flat lookup would silently return the default — this guards that bug.
    #[test]
    fn claude_accounts_settings_fallback_reads_nested_mode() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let runner = root.join("com.qontinui.runner");
        std::fs::create_dir_all(&runner).unwrap();

        let acct = root.join(".claude-personal");
        std::fs::create_dir_all(&acct).unwrap();

        // Only settings.json (no claude-accounts.json), mode nested.
        std::fs::write(
            runner.join("settings.json"),
            format!(
                "{{\"claude_config_dirs\":[{:?}],\
                  \"ai\":{{\"claude_cli\":{{\"account_selection_mode\":\"manual\"}}}}}}",
                acct.to_string_lossy()
            ),
        )
        .unwrap();

        let section = collect_claude_accounts_from(root, None, Some(("manual", "pinned"))).unwrap();
        assert_eq!(
            section.get("local_selection_mode").and_then(|v| v.as_str()),
            Some("manual"),
            "mode must come from nested ai.claude_cli, not a flat lookup"
        );
        assert_eq!(
            section.get("selection_source").and_then(|v| v.as_str()),
            Some("pinned")
        );
        assert_eq!(
            section.get("accounts").and_then(|v| v.as_str()),
            Some("personal")
        );
    }

    /// A roster that stores no mode reports the runner's default as the local
    /// mode — spelled as a LITERAL here, so changing the constant reddens this
    /// test as well as the bin crate's enum-agreement test.
    #[test]
    fn claude_accounts_roster_without_a_mode_reports_weighted_random() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let runner = root.join("com.qontinui.runner");
        let acct = root.join(".claude-personal");
        std::fs::create_dir_all(&acct).unwrap();
        write_roster(
            &runner,
            &format!("{{\"claude_config_dirs\":[{:?}]}}", acct.to_string_lossy()),
        );

        let section = collect_claude_accounts_from(root, None, None).unwrap();
        assert_eq!(
            section.get("local_selection_mode").and_then(|v| v.as_str()),
            Some("weighted_random")
        );
    }

    /// Shortcuts: detected via config-dir path OR launch-command mention in the
    /// profile text; omitted entirely when no profile is readable (fail-open).
    #[test]
    fn claude_accounts_shortcuts_from_profile_text() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let runner = root.join("com.qontinui.runner");

        let gmail = root.join(".claude-gmail");
        let work = root.join(".claude-work");
        std::fs::create_dir_all(&gmail).unwrap();
        std::fs::create_dir_all(&work).unwrap();

        write_roster(
            &runner,
            &format!(
                "{{\"claude_config_dirs\":[{:?},{:?}],\
                  \"claude_account_launch_commands\":{{{:?}:\"clw\"}}}}",
                gmail.to_string_lossy(),
                work.to_string_lossy(),
                work.to_string_lossy()
            ),
        );

        // Profile mentions gmail's config-dir path and work's launch command.
        let profile = format!(
            "$env:CLAUDE_CONFIG_DIR='{}'\nSet-Alias clw launch-work\nclw\n",
            gmail.to_string_lossy()
        );

        let section = collect_claude_accounts_from(root, Some(&profile), None).unwrap();
        assert_eq!(
            section.get("shortcut_gmail").and_then(|v| v.as_str()),
            Some("present"),
            "gmail detected via config-dir path"
        );
        assert_eq!(
            section.get("shortcut_work").and_then(|v| v.as_str()),
            Some("present"),
            "work detected via launch command 'clw'"
        );

        // No profile text → shortcut keys omitted.
        let no_profile = collect_claude_accounts_from(root, None, None).unwrap();
        assert!(no_profile.get("shortcut_gmail").is_none());
        assert!(no_profile.get("shortcut_work").is_none());
    }

    #[test]
    fn account_name_strips_claude_prefix_both_separators() {
        assert_eq!(account_name("C:\\Users\\x\\.claude-gmail"), "gmail");
        assert_eq!(account_name("/home/user/.claude-work"), "work");
        assert_eq!(account_name("/home/user/plain"), "plain");
        assert_eq!(account_name("C:\\Users\\x\\.claude-hotmail\\"), "hotmail");
    }

    // ------------------------------------------------------------------
    // harness section
    // ------------------------------------------------------------------

    /// A throwaway workspace root for the harness tests. NOT under
    /// `tempfile::tempdir()`'s guard because links created inside it are
    /// removed by `remove_dir_all` just fine; the explicit name makes a leaked
    /// one findable.
    fn harness_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "qontinui_harness_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// Create a link at `link` → `target` the way the README does: a symlink
    /// where the box allows one, else (Windows, directories only) a junction —
    /// the no-elevation arm. Returns false when neither could be made, so a
    /// test can SAY it skipped rather than pass vacuously.
    fn make_link(link: &Path, target: &Path, is_dir: bool) -> bool {
        #[cfg(unix)]
        {
            let _ = is_dir;
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            let made = if is_dir {
                std::os::windows::fs::symlink_dir(target, link).is_ok()
            } else {
                std::os::windows::fs::symlink_file(target, link).is_ok()
            };
            if made {
                return true;
            }
            if !is_dir {
                return false;
            }
            std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        }
    }

    /// Restores `XDG_CONFIG_HOME` on DROP, so a failed assert cannot leave the
    /// variable pointing at a deleted temp dir for every later test in this
    /// process. The manual restore this replaced ran only on the happy path,
    /// so one panic among the ~15 asserts below it leaked the override and
    /// turned one real failure into a cascade of unrelated ones that hides it.
    ///
    /// The LEAK is the whole mechanism. `env_lock()` itself recovers from
    /// poisoning (`ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner())`), so a
    /// poisoned mutex was never what propagated the failure.
    struct XdgConfigHomeGuard(Option<std::ffi::OsString>);

    impl XdgConfigHomeGuard {
        fn set(value: &Path) -> Self {
            let saved = std::env::var_os("XDG_CONFIG_HOME");
            std::env::set_var("XDG_CONFIG_HOME", value);
            Self(saved)
        }
    }

    impl Drop for XdgConfigHomeGuard {
        fn drop(&mut self) {
            match self.0.take() {
                Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
        }
    }

    /// The fake home dir the harness tests hand in as `home`: under `root` so
    /// one `remove_dir_all` cleans it, named so a leaked one is findable.
    fn harness_home(root: &Path) -> PathBuf {
        root.join("_home")
    }

    /// A compliant harness under `root`: the config repo with its `.git`, the
    /// three links, the tracked settings.json with hooks, one agent skill
    /// SOURCE plus its user-level junction under the fake home (what
    /// `install-agent-skills.ps1` leaves), the git hook, the tracked plan
    /// corpus. Returns false when the box cannot create links.
    fn compliant_harness(root: &Path) -> bool {
        let cfg = root.join(HARNESS_CONFIG_REPO_DIR);
        std::fs::create_dir_all(cfg.join(".git").join("hooks")).unwrap();
        std::fs::write(
            cfg.join(".git").join("hooks").join("prepare-commit-msg"),
            "#!/bin/sh\n",
        )
        .unwrap();
        std::fs::create_dir_all(cfg.join(".claude")).unwrap();
        std::fs::write(
            cfg.join(".claude").join("settings.json"),
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[]}]}}"#,
        )
        .unwrap();
        std::fs::write(cfg.join("CLAUDE.md"), "# guidelines\n").unwrap();
        std::fs::create_dir_all(cfg.join("scripts")).unwrap();
        std::fs::write(cfg.join("scripts").join("dev-start.ps1"), "param()\n").unwrap();
        // install-repo-git-hooks.sh: the roster it reads, and the hook it
        // arms for the one repo that roster declares today.
        std::fs::write(
            cfg.join("scripts").join("repo-git-hooks.json"),
            r#"{"hooks":[{"repo":"qontinui-runner","hook_type":"pre-push"}]}"#,
        )
        .unwrap();
        let runner_hooks = root.join("qontinui-runner").join(".git").join("hooks");
        std::fs::create_dir_all(&runner_hooks).unwrap();
        write_managed_hook(&runner_hooks.join("pre-push"));
        let skill_src = cfg.join(".agents").join("skills").join("coord");
        std::fs::create_dir_all(&skill_src).unwrap();
        std::fs::create_dir_all(root.join(HARNESS_PLANS_REPO_DIR).join("plans")).unwrap();
        let skills_root = harness_home(root).join(".agents").join("skills");
        std::fs::create_dir_all(&skills_root).unwrap();

        make_link(&root.join(".claude"), &cfg.join(".claude"), true)
            && make_link(&root.join("CLAUDE.md"), &cfg.join("CLAUDE.md"), false)
            && make_link(
                &root.join("dev-start.ps1"),
                &cfg.join("scripts").join("dev-start.ps1"),
                false,
            )
            && make_link(&skills_root.join("coord"), &skill_src, true)
    }

    fn harness_value<'a>(section: &'a Section, key: &str) -> &'a str {
        section
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{key} missing or not a string: {section:?}"))
    }

    /// The compliant shape reads `present` everywhere, `(a)` for the
    /// invariant, and the tracked corpus as a root-relative forward-slash
    /// path — the exact reading two compliant boxes with different roots must
    /// agree on. Every value is a string (envelope contract).
    #[test]
    fn harness_compliant_root_reads_present_and_root_relative() {
        // This is the one harness test that hands in a `home`, so both
        // git-hook keys reach `git_hooks_dir`'s global-config rung and read
        // `$XDG_CONFIG_HOME`. Pin it, or a `core.hooksPath` in the HOST's
        // global git config -- or a sibling test's override racing this one
        // -- decides an assertion about the fake tree.
        let _env_lock = env_lock();
        let root = harness_root("compliant");
        let _xdg_guard = XdgConfigHomeGuard::set(&root.join("_xdg"));
        if !compliant_harness(&root) {
            eprintln!("skipping: this box cannot create symlinks or junctions");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let plans = root
            .join(HARNESS_PLANS_REPO_DIR)
            .join("plans")
            .display()
            .to_string();
        let home = harness_home(&root);
        let section = collect_harness_under(
            &root,
            &PlansDirReading::Read(Some(plans)),
            None,
            Some(&home),
            WorkspaceRootKind::Declared,
        );

        for (k, v) in &section {
            assert!(
                v.is_string(),
                "envelope contract: {k} must be a string, got {v:?}"
            );
        }
        assert_eq!(harness_value(&section, "link_claude_dir"), "present");
        assert_eq!(harness_value(&section, "link_claude_md"), "present");
        assert_eq!(harness_value(&section, "link_dev_start"), "present");
        assert_eq!(harness_value(&section, "config_repo"), "present");
        // Read THROUGH the root's `.claude` link, not from the clone.
        assert_eq!(harness_value(&section, "root_settings_hooks"), "present");
        assert_eq!(harness_value(&section, "installer_agent_skills"), "present");
        assert_eq!(harness_value(&section, "installer_git_hooks"), "present");
        assert_eq!(
            harness_value(&section, "installer_repo_git_hooks"),
            "present"
        );
        // No config root handed in → the roster cannot be read → absent.
        assert_eq!(
            harness_value(&section, "installer_claude_accounts"),
            "absent"
        );
        assert_eq!(
            harness_value(&section, "plans_dir_relative"),
            "qontinui-dev-notes/plans"
        );
        assert_eq!(harness_value(&section, "invariant_class"), "(a)");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A bare root — nothing installed — is still a stated observation: every
    /// key `absent`, the invariant `(a)`, the tier `unset`. Never a dropped
    /// section.
    #[test]
    fn harness_bare_root_reads_absent_everywhere() {
        let root = harness_root("bare");
        let section = collect_harness_under(
            &root,
            &PlansDirReading::Read(None),
            None,
            None,
            WorkspaceRootKind::Declared,
        );
        for key in [
            "link_claude_dir",
            "link_claude_md",
            "link_dev_start",
            "config_repo",
            "root_settings_hooks",
            "installer_agent_skills",
            "installer_claude_accounts",
            "installer_git_hooks",
        ] {
            assert_eq!(harness_value(&section, key), "absent", "{key}");
        }
        assert_eq!(
            harness_value(&section, "installer_repo_git_hooks"),
            "absent"
        );
        assert_eq!(harness_value(&section, "plans_dir_relative"), "unset");
        assert_eq!(harness_value(&section, "invariant_class"), "(a)");
        assert_eq!(harness_value(&section, HARNESS_SCOPE_KEY), "declared");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The section publishes WHICH rung resolved the root it probed, verbatim
    /// from `WorkspaceRootKind::wire()` — the value set qontinui-web's
    /// `_DERIVED_KEYS["harness"]` registration documents. Every variant: the
    /// table is built through an exhaustive `match` with no wildcard, so a new
    /// rung fails to COMPILE here until it is given an expected wire value.
    /// The key name itself is pinned because the web registration is keyed on
    /// it.
    #[test]
    fn harness_publishes_the_workspace_root_kind() {
        fn expected_wire(kind: WorkspaceRootKind) -> &'static str {
            match kind {
                WorkspaceRootKind::Declared => "declared",
                WorkspaceRootKind::Discovered => "discovered",
                WorkspaceRootKind::SessionRepoParent => "session_repo_parent",
                WorkspaceRootKind::HomeDefault => "home_default",
                WorkspaceRootKind::Unresolved => "unresolved",
            }
        }
        assert_eq!(HARNESS_SCOPE_KEY, "harness_scope_kind");
        let root = harness_root("scope");
        for kind in [
            WorkspaceRootKind::Declared,
            WorkspaceRootKind::Discovered,
            WorkspaceRootKind::SessionRepoParent,
            WorkspaceRootKind::HomeDefault,
            WorkspaceRootKind::Unresolved,
        ] {
            let wire = expected_wire(kind);
            let section =
                collect_harness_under(&root, &PlansDirReading::Read(None), None, None, kind);
            assert_eq!(harness_value(&section, HARNESS_SCOPE_KEY), wire);
            assert!(section[HARNESS_SCOPE_KEY].is_string(), "envelope contract");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Clause (b): `<root>/plans` is a link to the tracked corpus.
    /// Clause (c): it is a real directory — a second writable corpus, which the
    /// section REPORTS and never touches (D3): the directory must survive the
    /// capture untouched.
    #[test]
    fn harness_invariant_class_b_and_c() {
        let root = harness_root("invariant");
        let tracked = root.join(HARNESS_PLANS_REPO_DIR).join("plans");
        std::fs::create_dir_all(&tracked).unwrap();

        if make_link(&root.join("plans"), &tracked, true) {
            let section = collect_harness_under(
                &root,
                &PlansDirReading::Read(None),
                None,
                None,
                WorkspaceRootKind::Declared,
            );
            assert_eq!(harness_value(&section, "invariant_class"), "(b)");
            // Remove the link only (never the target). On Windows a directory
            // symlink/junction is removed as a directory.
            #[cfg(windows)]
            std::fs::remove_dir(root.join("plans")).unwrap();
            #[cfg(unix)]
            std::fs::remove_file(root.join("plans")).unwrap();
        } else {
            eprintln!("skipping (b): this box cannot create symlinks or junctions");
        }

        std::fs::create_dir_all(root.join("plans")).unwrap();
        std::fs::write(root.join("plans").join("stray.md"), "# a second corpus\n").unwrap();
        let section = collect_harness_under(
            &root,
            &PlansDirReading::Read(None),
            None,
            None,
            WorkspaceRootKind::Declared,
        );
        assert_eq!(harness_value(&section, "invariant_class"), "(c)");
        assert!(
            root.join("plans").join("stray.md").is_file(),
            "report-only: the second corpus must be left exactly where it was"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A link that exists but resolves elsewhere is `foreign`, not `present`:
    /// the harness a session would actually load from is a different tree.
    #[test]
    fn harness_link_pointing_elsewhere_is_foreign() {
        let root = harness_root("foreign");
        let cfg = root.join(HARNESS_CONFIG_REPO_DIR);
        std::fs::create_dir_all(cfg.join(".claude")).unwrap();
        let elsewhere = root.join("some-other-checkout").join(".claude");
        std::fs::create_dir_all(&elsewhere).unwrap();
        if !make_link(&root.join(".claude"), &elsewhere, true) {
            eprintln!("skipping: this box cannot create symlinks or junctions");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let section = collect_harness_under(
            &root,
            &PlansDirReading::Read(None),
            None,
            None,
            WorkspaceRootKind::Declared,
        );
        assert_eq!(harness_value(&section, "link_claude_dir"), "foreign");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The two plain-file forms the README sanctions read `present`; a real
    /// `.claude` directory (a copy, which goes stale) reads `foreign`, and so
    /// does a `CLAUDE.md` with its own contents.
    #[test]
    fn harness_plain_file_forms() {
        let root = harness_root("plain");
        std::fs::write(
            root.join("CLAUDE.md"),
            "\n@qontinui-claude-config/CLAUDE.md\n\n",
        )
        .unwrap();
        std::fs::write(
            root.join("dev-start.ps1"),
            "# forwarder\n& \"$PSScriptRoot\\qontinui-claude-config\\scripts\\dev-start.ps1\" @args\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        let section = collect_harness_under(
            &root,
            &PlansDirReading::Read(None),
            None,
            None,
            WorkspaceRootKind::Declared,
        );
        assert_eq!(harness_value(&section, "link_claude_md"), "present");
        assert_eq!(harness_value(&section, "link_dev_start"), "present");
        assert_eq!(harness_value(&section, "link_claude_dir"), "foreign");

        std::fs::write(root.join("CLAUDE.md"), "# my own guidelines\n").unwrap();
        let section = collect_harness_under(
            &root,
            &PlansDirReading::Read(None),
            None,
            None,
            WorkspaceRootKind::Declared,
        );
        assert_eq!(harness_value(&section, "link_claude_md"), "foreign");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Pure classification over shapes this box may not be able to create.
    #[test]
    fn harness_link_state_is_pure_over_shapes() {
        let root = Path::new(if cfg!(windows) { "C:\\ws" } else { "/ws" });
        let expected = root.join(HARNESS_CONFIG_REPO_DIR).join(".claude");
        assert_eq!(
            link_state(&PathShape::Missing, &expected, never_plain_ok),
            "absent"
        );
        assert_eq!(
            link_state(&PathShape::Dir, &expected, never_plain_ok),
            "foreign"
        );
        assert_eq!(
            link_state(&PathShape::Unreadable, &expected, never_plain_ok),
            "unknown"
        );
        // A dangling link is `foreign` EVEN WHEN its literal target is the
        // right relative path (the config repo not cloned yet): `present`
        // means "present and resolving" (plan Phase 2), and the doctor and
        // the bootstrap both read a dangling link as broken. Review round 1
        // finding 10 — the previous reading was `present`.
        let dangling_right = PathShape::Link {
            resolved: None,
            raw_target: PathBuf::from(HARNESS_CONFIG_REPO_DIR).join(".claude"),
        };
        assert_eq!(
            link_state(&dangling_right, &expected, never_plain_ok),
            "foreign"
        );
        let dangling_wrong = PathShape::Link {
            resolved: None,
            raw_target: PathBuf::from("nowhere/.claude"),
        };
        assert_eq!(
            link_state(&dangling_wrong, &expected, never_plain_ok),
            "foreign"
        );
        let resolved_right = PathShape::Link {
            resolved: Some(expected.clone()),
            raw_target: PathBuf::from(HARNESS_CONFIG_REPO_DIR).join(".claude"),
        };
        assert_eq!(
            link_state(&resolved_right, &expected, never_plain_ok),
            "present"
        );
        let resolved_elsewhere = PathShape::Link {
            resolved: Some(root.join("other").join(".claude")),
            raw_target: PathBuf::from("other/.claude"),
        };
        assert_eq!(
            link_state(&resolved_elsewhere, &expected, never_plain_ok),
            "foreign"
        );
        // Plain-file acceptance is the caller's predicate, not the shape's.
        let file = PathShape::File {
            contents: Some("@qontinui-claude-config/CLAUDE.md\n".into()),
        };
        assert_eq!(link_state(&file, &expected, claude_md_plain_ok), "present");
        assert_eq!(link_state(&file, &expected, never_plain_ok), "foreign");
        assert_eq!(
            link_state(
                &PathShape::File { contents: None },
                &expected,
                never_plain_ok
            ),
            "unknown"
        );
    }

    /// A REAL dangling link on disk — the shape `path_shape` reads for a link
    /// whose target was never cloned — is `foreign`, not `present`, through
    /// the whole collector. A junction (the README's Windows arm) is created
    /// without its target existing, which is exactly how a bootstrap that
    /// linked before cloning leaves a box.
    #[test]
    fn harness_dangling_link_is_foreign() {
        let root = harness_root("dangling");
        let cfg = root.join(HARNESS_CONFIG_REPO_DIR);
        // NOT created: the link's target does not exist.
        if !make_link(&root.join(".claude"), &cfg.join(".claude"), true) {
            eprintln!("skipping: this box cannot create a dangling symlink or junction");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let shape = path_shape(&root.join(".claude"));
        assert!(
            matches!(shape, PathShape::Link { resolved: None, .. }),
            "expected a dangling link shape, got {shape:?}"
        );
        let section = collect_harness_under(
            &root,
            &PlansDirReading::Read(None),
            None,
            None,
            WorkspaceRootKind::Declared,
        );
        assert_eq!(harness_value(&section, "link_claude_dir"), "foreign");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The `dev-start.ps1` plain-file predicate accepts only a forwarding
    /// LINE — first non-blank char `&`, a quote, the tracked path — matching
    /// the capability doctor's grep. A file that merely mentions the path
    /// (a comment; the real script naming itself) is a stale copy, `foreign`.
    #[test]
    fn harness_dev_start_shim_predicate_matches_the_doctor() {
        assert!(dev_start_plain_ok(
            "& \"$PSScriptRoot\\qontinui-claude-config\\scripts\\dev-start.ps1\" @args\n"
        ));
        assert!(dev_start_plain_ok(
            "# forwarder\n   &  '$PSScriptRoot/qontinui-claude-config/scripts/dev-start.ps1' @args\r\n"
        ));
        assert!(
            !dev_start_plain_ok("# see qontinui-claude-config/scripts/dev-start.ps1\nparam()\n"),
            "a comment naming the path is not a forwarder"
        );
        assert!(
            !dev_start_plain_ok("Write-Host qontinui-claude-config\\scripts\\dev-start.ps1\n"),
            "the path on a non-call line is not a forwarder"
        );
        assert!(
            !dev_start_plain_ok("& \"$PSScriptRoot\\other\\dev-start.ps1\" @args\n"),
            "a call to some other script is not the harness's"
        );
        assert!(
            !dev_start_plain_ok("& qontinui-claude-config/scripts/dev-start.ps1\n"),
            "the doctor's predicate needs the opening quote"
        );
    }

    /// Pure invariant classification, including the two arms a filesystem
    /// test cannot easily stage (a dangling link; a link to a foreign corpus).
    #[test]
    fn harness_invariant_class_is_pure_over_shapes() {
        let root = Path::new(if cfg!(windows) { "C:\\ws" } else { "/ws" });
        let tracked = root.join(HARNESS_PLANS_REPO_DIR).join("plans");
        assert_eq!(invariant_class(&PathShape::Missing, &tracked), "(a)");
        assert_eq!(invariant_class(&PathShape::Dir, &tracked), "(c)");
        assert_eq!(
            invariant_class(
                &PathShape::Link {
                    resolved: Some(tracked.clone()),
                    raw_target: tracked.clone(),
                },
                &tracked
            ),
            "(b)"
        );
        assert_eq!(
            invariant_class(
                &PathShape::Link {
                    resolved: Some(root.join("elsewhere").join("plans")),
                    raw_target: PathBuf::from("elsewhere/plans"),
                },
                &tracked
            ),
            "(c)",
            "a link to a foreign corpus is a second writable corpus"
        );
        assert_eq!(
            invariant_class(
                &PathShape::Link {
                    resolved: None,
                    raw_target: tracked.clone(),
                },
                &tracked
            ),
            "unknown"
        );
        assert_eq!(
            invariant_class(&PathShape::File { contents: None }, &tracked),
            "unknown"
        );
        assert_eq!(invariant_class(&PathShape::Unreadable, &tracked), "unknown");
    }

    /// `plans_dir_relative`: unset / inside / outside / unread — and never the
    /// absolute path, which would differ on every box by construction.
    #[test]
    fn harness_plans_dir_relative_arms() {
        let root = harness_root("plansdir");
        assert_eq!(
            plans_dir_relative(&root, &PlansDirReading::Read(None)),
            "unset"
        );
        assert_eq!(
            plans_dir_relative(&root, &PlansDirReading::Unread),
            "unread"
        );

        // Inside, existing: canonical comparison, forward slashes, no root.
        let inside = root.join(HARNESS_PLANS_REPO_DIR).join("plans");
        std::fs::create_dir_all(&inside).unwrap();
        let rendered = plans_dir_relative(
            &root,
            &PlansDirReading::Read(Some(inside.display().to_string())),
        );
        assert_eq!(rendered, "qontinui-dev-notes/plans");
        assert!(
            !rendered.contains(&normalize_lexical(&root)),
            "the absolute root must never be published: {rendered}"
        );

        // A doubled separator in the setting reads the same as the plain
        // spelling — never `/qontinui-dev-notes/plans`.
        let doubled = format!(
            "{}//{}/plans",
            normalize_lexical(&root),
            HARNESS_PLANS_REPO_DIR
        );
        assert_eq!(
            plans_dir_relative(&root, &PlansDirReading::Read(Some(doubled))),
            "qontinui-dev-notes/plans"
        );

        // Inside, NOT existing yet: lexical comparison still renders it.
        let planned = root.join("qontinui-dev-notes").join("plans-next");
        assert_eq!(
            plans_dir_relative(
                &root,
                &PlansDirReading::Read(Some(planned.display().to_string()))
            ),
            "qontinui-dev-notes/plans-next"
        );

        // Outside: a sibling of the root, existing or not.
        let outside = root.parent().unwrap().join("somewhere-else").join("plans");
        assert_eq!(
            plans_dir_relative(
                &root,
                &PlansDirReading::Read(Some(outside.display().to_string()))
            ),
            "outside-workspace"
        );
        // A prefix that is not a path-component boundary is outside too.
        let lookalike = PathBuf::from(format!("{}-other", root.display())).join("plans");
        assert_eq!(
            plans_dir_relative(
                &root,
                &PlansDirReading::Read(Some(lookalike.display().to_string()))
            ),
            "outside-workspace"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The accounts installer's render is judged through the roster the runner
    /// itself reads, and only counts when a listed config dir is really there.
    #[test]
    fn harness_claude_accounts_installed_reads_the_roster() {
        let cfg_root = harness_root("roster");
        assert!(!claude_accounts_installed(Some(&cfg_root)));
        assert!(!claude_accounts_installed(None));
        let runner_dir = cfg_root.join("com.qontinui.runner");
        std::fs::create_dir_all(&runner_dir).unwrap();
        let acct = cfg_root.join(".claude-gmail");
        let roster = runner_dir.join("claude-accounts.json");
        std::fs::write(
            &roster,
            format!(
                r#"{{"claude_config_dirs":["{}"]}}"#,
                acct.display().to_string().replace('\\', "\\\\")
            ),
        )
        .unwrap();
        assert!(
            !claude_accounts_installed(Some(&cfg_root)),
            "a roster naming a dir that does not exist is not an install"
        );
        std::fs::create_dir_all(&acct).unwrap();
        assert!(claude_accounts_installed(Some(&cfg_root)));
        let _ = std::fs::remove_dir_all(&cfg_root);
    }

    /// `root_settings_hooks` reads the ROOT's `.claude/settings.json` — what a
    /// session there loads — and an empty `hooks` object is not wired (the
    /// uninstall arm leaves exactly that behind). The clone's own tracked
    /// settings.json is deliberately NOT consulted: it carries hooks on every
    /// checkout and would read `present` on a box with no `.claude` at all
    /// (review round 1 finding 11).
    #[test]
    fn harness_root_settings_hooks_reads_the_root_not_the_clone() {
        let root = harness_root("guard");
        let cfg = root.join(HARNESS_CONFIG_REPO_DIR);
        std::fs::create_dir_all(cfg.join(".claude")).unwrap();
        std::fs::write(
            cfg.join(".claude").join("settings.json"),
            r#"{"hooks":{"Stop":[]}}"#,
        )
        .unwrap();
        assert!(
            !root_settings_hooks(&root),
            "the clone's tracked hooks are not the root's"
        );
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        let settings = root.join(".claude").join("settings.json");
        std::fs::write(&settings, r#"{"hooks":{}}"#).unwrap();
        assert!(!root_settings_hooks(&root));
        std::fs::write(&settings, r#"{"permissions":{}}"#).unwrap();
        assert!(!root_settings_hooks(&root));
        std::fs::write(&settings, r#"{"hooks":{"Stop":[]}}"#).unwrap();
        assert!(root_settings_hooks(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `installer_agent_skills` reads the INSTALL ROOT (`<home>/.agents/skills`)
    /// the way `install-agent-skills.ps1 -Check` does, never the tracked
    /// source: a clone with skills and no install is `absent`; a real
    /// directory at the install root is MISPOINTED, not wired; a link to some
    /// other checkout's copy is drift, not wired; a link to the source is
    /// wired; `_`/`.`-prefixed source dirs are not skills (review round 1
    /// finding 11).
    #[test]
    fn harness_agent_skills_read_the_install_root_not_the_source() {
        let root = harness_root("skills");
        let cfg = root.join(HARNESS_CONFIG_REPO_DIR);
        let src = cfg.join(".agents").join("skills");
        std::fs::create_dir_all(src.join("coord")).unwrap();
        std::fs::create_dir_all(src.join("_shared")).unwrap();
        std::fs::create_dir_all(src.join(".hidden")).unwrap();
        let home = harness_home(&root);
        let install = home.join(".agents").join("skills");
        std::fs::create_dir_all(&install).unwrap();

        let names: Vec<String> = agent_skill_sources(&cfg)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["coord".to_string()],
            "prefixed dirs are not skills"
        );

        assert!(
            !agent_skills_installed(&cfg, None),
            "no home, no install root"
        );
        assert!(
            !agent_skills_installed(&cfg, Some(&home)),
            "a tracked source with nothing installed is absent"
        );

        std::fs::create_dir_all(install.join("coord")).unwrap();
        assert!(
            !agent_skills_installed(&cfg, Some(&home)),
            "a real directory at the install root is MISPOINTED, not wired"
        );
        std::fs::remove_dir(install.join("coord")).unwrap();

        let other = root
            .join("other-checkout")
            .join(".agents")
            .join("skills")
            .join("coord");
        std::fs::create_dir_all(&other).unwrap();
        if !make_link(&install.join("coord"), &other, true) {
            eprintln!("skipping the link arms: this box cannot create symlinks or junctions");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        assert!(
            !agent_skills_installed(&cfg, Some(&home)),
            "a link to another checkout's copy is drift, not wired"
        );
        #[cfg(windows)]
        std::fs::remove_dir(install.join("coord")).unwrap();
        #[cfg(unix)]
        std::fs::remove_file(install.join("coord")).unwrap();

        assert!(make_link(&install.join("coord"), &src.join("coord"), true));
        assert!(agent_skills_installed(&cfg, Some(&home)));

        // A `_`-prefixed source wired alone does not count: it is not a skill.
        #[cfg(windows)]
        std::fs::remove_dir(install.join("coord")).unwrap();
        #[cfg(unix)]
        std::fs::remove_file(install.join("coord")).unwrap();
        assert!(make_link(
            &install.join("_shared"),
            &src.join("_shared"),
            true
        ));
        assert!(!agent_skills_installed(&cfg, Some(&home)));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `git_hooks_dir` mirrors `git rev-parse --git-path hooks` from file
    /// reads: a `.git` directory, a linked worktree's `.git` FILE (`gitdir:`)
    /// plus its `commondir`, and `core.hooksPath` in the repo's config
    /// (absolute, relative to the worktree, `~/`-expanded) or the global one,
    /// local winning (review round 1 finding 12).
    #[test]
    fn harness_git_hooks_dir_honours_hookspath_and_linked_worktrees() {
        // The global-config arm reads `$XDG_CONFIG_HOME/git/config`; pin it
        // under the fake home so a real one on this box cannot answer.
        let _env_lock = env_lock();
        let root = harness_root("hooksdir");
        let home = harness_home(&root);
        std::fs::create_dir_all(&home).unwrap();
        let xdg = home.join("xdg");
        std::fs::create_dir_all(xdg.join("git")).unwrap();
        let _xdg_guard = XdgConfigHomeGuard::set(&xdg);

        // No `.git` at all.
        let bare = root.join("not-a-repo");
        std::fs::create_dir_all(&bare).unwrap();
        assert_eq!(git_hooks_dir(&bare, Some(&home)), None);

        // A primary checkout: `<repo>/.git/hooks`.
        let primary = root.join("primary");
        std::fs::create_dir_all(primary.join(".git").join("hooks")).unwrap();
        std::fs::write(
            primary.join(".git").join("config"),
            "[core]\n\tbare = false\n",
        )
        .unwrap();
        assert_eq!(
            git_hooks_dir(&primary, Some(&home)),
            Some(primary.join(".git").join("hooks"))
        );

        // A linked worktree: `.git` is a FILE naming the admin dir, whose
        // `commondir` names the main `.git`; hooks live under the COMMON dir.
        let admin = primary.join(".git").join("worktrees").join("wt1");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let linked = root.join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        let got = git_hooks_dir(&linked, Some(&home)).expect("gitdir file parses");
        assert!(
            same_place(&got, &primary.join(".git").join("hooks")),
            "linked worktree must resolve to the MAIN checkout's hooks dir, got {}",
            got.display()
        );

        // A malformed gitdir file is None, not a guess.
        let broken = root.join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join(".git"), "not a gitdir line\n").unwrap();
        assert_eq!(git_hooks_dir(&broken, Some(&home)), None);

        // core.hooksPath, absolute.
        let custom = root.join("custom-hooks");
        std::fs::write(
            primary.join(".git").join("config"),
            format!(
                "[core]\n\tbare = false\n\thooksPath = {}\n",
                custom.display().to_string().replace('\\', "/")
            ),
        )
        .unwrap();
        let got = git_hooks_dir(&primary, Some(&home)).unwrap();
        assert_eq!(normalize_lexical(&got), normalize_lexical(&custom));
        // ...and the linked worktree follows the common config too.
        let got = git_hooks_dir(&linked, Some(&home)).unwrap();
        assert_eq!(normalize_lexical(&got), normalize_lexical(&custom));

        // core.hooksPath, relative: relative to the worktree top level.
        std::fs::write(
            primary.join(".git").join("config"),
            "[core]\n\thooksPath = .githooks\n",
        )
        .unwrap();
        assert_eq!(
            git_hooks_dir(&primary, Some(&home)),
            Some(primary.join(".githooks"))
        );

        // core.hooksPath, `~/`-expanded; quoted value; last occurrence wins.
        std::fs::write(
            primary.join(".git").join("config"),
            "[core]\n\thooksPath = .githooks\n\thooksPath = \"~/git-hooks\"\n",
        )
        .unwrap();
        assert_eq!(
            git_hooks_dir(&primary, Some(&home)),
            Some(home.join("git-hooks"))
        );

        // Global config applies when the repo sets nothing — the XDG file
        // when `~/.gitconfig` is silent, `~/.gitconfig` first when both speak
        // — and local wins over either.
        std::fs::write(primary.join(".git").join("config"), "[user]\n\tname = x\n").unwrap();
        std::fs::write(
            xdg.join("git").join("config"),
            "[core]\n\thooksPath = ~/xdg-hooks\n",
        )
        .unwrap();
        assert_eq!(
            git_hooks_dir(&primary, Some(&home)),
            Some(home.join("xdg-hooks"))
        );
        std::fs::write(
            home.join(".gitconfig"),
            "[core]\n\thooksPath = ~/global-hooks\n",
        )
        .unwrap();
        assert_eq!(
            git_hooks_dir(&primary, Some(&home)),
            Some(home.join("global-hooks"))
        );
        std::fs::write(
            primary.join(".git").join("config"),
            "[core]\n\thooksPath = .local-hooks\n",
        )
        .unwrap();
        assert_eq!(
            git_hooks_dir(&primary, Some(&home)),
            Some(primary.join(".local-hooks"))
        );

        // extensions.worktreeConfig: the admin dir's config.worktree wins.
        std::fs::write(
            primary.join(".git").join("config"),
            "[extensions]\n\tworktreeConfig = true\n[core]\n\thooksPath = .local-hooks\n",
        )
        .unwrap();
        std::fs::write(
            admin.join("config.worktree"),
            "[core]\n\thooksPath = .wt-hooks\n",
        )
        .unwrap();
        assert_eq!(
            git_hooks_dir(&linked, Some(&home)),
            Some(linked.join(".wt-hooks"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The minimal git-config reader: section headers case-insensitive, a
    /// subsection does not match its parent, comments skipped, quotes
    /// stripped, last value wins.
    #[test]
    fn harness_git_config_value_reads_the_shapes_git_writes() {
        let text = "; comment\n[Core]\n# comment\n\tHooksPath = a\n[core \"sub\"]\n\thooksPath = b\n[core]\n\thooksPath = \"c d\"\n";
        assert_eq!(
            git_config_value(text, "core", "hookspath").as_deref(),
            Some("c d")
        );
        assert_eq!(git_config_value(text, "core", "bare"), None);
        assert_eq!(git_config_value("", "core", "hookspath"), None);
        assert!(git_config_bool(
            "[extensions]\n\tworktreeConfig = True\n",
            "extensions",
            "worktreeconfig"
        ));
        assert!(!git_config_bool(
            "[extensions]\n\tworktreeConfig = false\n",
            "extensions",
            "worktreeconfig"
        ));
        assert!(!git_config_bool("", "extensions", "worktreeconfig"));
    }

    /// `installer_git_hooks` through the collector follows `core.hooksPath`:
    /// a hook sitting in `.git/hooks` while the repo's config points git
    /// elsewhere is NOT installed where git would run it.
    #[test]
    fn harness_installer_git_hooks_follows_hookspath() {
        let root = harness_root("githook");
        let cfg = root.join(HARNESS_CONFIG_REPO_DIR);
        std::fs::create_dir_all(cfg.join(".git").join("hooks")).unwrap();
        std::fs::write(
            cfg.join(".git").join("hooks").join("prepare-commit-msg"),
            "#!/bin/sh\n",
        )
        .unwrap();
        let section = collect_harness_under(
            &root,
            &PlansDirReading::Read(None),
            None,
            None,
            WorkspaceRootKind::Declared,
        );
        assert_eq!(harness_value(&section, "installer_git_hooks"), "present");

        std::fs::write(
            cfg.join(".git").join("config"),
            "[core]\n\thooksPath = .githooks\n",
        )
        .unwrap();
        let section = collect_harness_under(
            &root,
            &PlansDirReading::Read(None),
            None,
            None,
            WorkspaceRootKind::Declared,
        );
        assert_eq!(
            harness_value(&section, "installer_git_hooks"),
            "absent",
            "the hook in .git/hooks is not where git runs hooks from here"
        );
        std::fs::create_dir_all(cfg.join(".githooks")).unwrap();
        std::fs::write(
            cfg.join(".githooks").join("prepare-commit-msg"),
            "#!/bin/sh\n",
        )
        .unwrap();
        let section = collect_harness_under(
            &root,
            &PlansDirReading::Read(None),
            None,
            None,
            WorkspaceRootKind::Declared,
        );
        assert_eq!(harness_value(&section, "installer_git_hooks"), "present");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `plans_dir_relative` edge cases (review round 1 finding 13): a
    /// root-anchored POSIX spelling is absolute on Windows too and is never
    /// published verbatim as a relative path; a configured dir that does not
    /// exist is compared against BOTH spellings of the root; a genuinely
    /// relative spelling still renders as itself.
    #[test]
    fn harness_plans_dir_relative_absolute_edge_cases() {
        let root = harness_root("plansdir-edges");
        for anchored in ["/somewhere/plans", "\\somewhere\\plans"] {
            let rendered =
                plans_dir_relative(&root, &PlansDirReading::Read(Some(anchored.to_string())));
            assert_eq!(
                rendered, "outside-workspace",
                "{anchored:?} is root-anchored, never a path under the root"
            );
        }
        assert!(is_absolute_any_platform(Path::new("/x")));
        assert!(is_absolute_any_platform(Path::new("\\x")));
        assert!(!is_absolute_any_platform(Path::new("x/y")));
        assert!(!is_absolute_any_platform(Path::new("./x")));

        // A genuinely relative value is published normalized, as before.
        assert_eq!(
            plans_dir_relative(
                &root,
                &PlansDirReading::Read(Some("./qontinui-dev-notes\\plans".to_string()))
            ),
            "qontinui-dev-notes/plans"
        );

        // Not existing yet, spelled with the CANONICAL root: inside.
        if let Ok(canon) = std::fs::canonicalize(&root) {
            let planned = canon.join("qontinui-dev-notes").join("plans-later");
            assert_eq!(
                plans_dir_relative(
                    &root,
                    &PlansDirReading::Read(Some(planned.display().to_string()))
                ),
                "qontinui-dev-notes/plans-later"
            );
        }
        // Not existing yet, spelled with the root as handed in: inside.
        let planned = root.join("qontinui-dev-notes").join("plans-later");
        assert_eq!(
            plans_dir_relative(
                &root,
                &PlansDirReading::Read(Some(planned.display().to_string()))
            ),
            "qontinui-dev-notes/plans-later"
        );
        // A prefix match is NOT a descendant. `normalize_lexical` folds no
        // `.`/`..`, so without `fold_lexical` the declared arm renders
        // `<root>/../evil/plans` as the root-relative-looking `../evil/plans`
        // -- a path outside the root, published as though it were inside.
        let escaping = root.join("..").join("evil").join("plans");
        assert_eq!(
            plans_dir_relative(
                &root,
                &PlansDirReading::Read(Some(escaping.display().to_string()))
            ),
            "outside-workspace",
            "a `..` component escapes the root however it is spelled"
        );
        // A `.` component is the same class, but folds INSIDE rather than
        // out: it must not survive into a published rendering, where it would
        // read as a difference against a box whose operator spelled the same
        // directory plainly. Note this path does not exist, so it is the
        // declared arm answering -- folding has to work without the filesystem.
        let dotted = root.join(".").join("qontinui-dev-notes").join("plans");
        assert_eq!(
            plans_dir_relative(
                &root,
                &PlansDirReading::Read(Some(dotted.display().to_string()))
            ),
            "qontinui-dev-notes/plans",
            "a `.` component is folded, not published"
        );

        // The root itself, existing.
        assert_eq!(
            plans_dir_relative(
                &root,
                &PlansDirReading::Read(Some(root.display().to_string()))
            ),
            "."
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// REGRESSION. The published value must not move when the SETTING did not.
    ///
    /// With `<root>/qontinui-dev-notes` a link onto another tree, resolving
    /// the configured path physically leaves the workspace root, so the
    /// canonical-only comparison called it `outside-workspace` — but only
    /// once `plans` existed, because an absent directory has no canonical
    /// form and fell through to the lexical arm. The same unchanged setting
    /// therefore published `qontinui-dev-notes/plans` before someone created
    /// the directory and `outside-workspace` after: drift with no change
    /// behind it. Both readings must be the declared, comparable one.
    #[test]
    fn harness_plans_dir_relative_is_stable_across_a_linked_component() {
        let root = harness_root("plansdir-linked");
        let external = harness_root("plansdir-linked-ext");
        let real_notes = external.join("real-dev-notes");
        std::fs::create_dir_all(&real_notes).unwrap();

        if !make_link(&root.join(HARNESS_PLANS_REPO_DIR), &real_notes, true) {
            eprintln!("skipping: this box cannot create symlinks or junctions");
            let _ = std::fs::remove_dir_all(&root);
            let _ = std::fs::remove_dir_all(&external);
            return;
        }

        // The operator's spelling — through the link, under the root.
        let configured = root
            .join(HARNESS_PLANS_REPO_DIR)
            .join("plans")
            .display()
            .to_string();
        let reading = PlansDirReading::Read(Some(configured));

        // Before the directory exists.
        assert_eq!(
            plans_dir_relative(&root, &reading),
            "qontinui-dev-notes/plans",
            "an absent plans dir renders from the declared spelling"
        );

        // Create it THROUGH the link, so it now canonicalises outside the root.
        std::fs::create_dir_all(real_notes.join("plans")).unwrap();
        assert_eq!(
            plans_dir_relative(&root, &reading),
            "qontinui-dev-notes/plans",
            "creating the directory must not change the published value"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&external);
    }

    /// Windows: a setting typed in a different letter case than the directory
    /// on disk publishes the on-disk case once it exists, so two boxes pointing
    /// at one directory do not drift over capitalisation. A not-yet-existing
    /// path has no on-disk case, so it publishes the declared spelling.
    #[cfg(windows)]
    #[test]
    fn harness_plans_dir_relative_publishes_the_on_disk_case() {
        let root = harness_root("plansdir-case");
        let configured = format!(
            "{}/Qontinui-Dev-Notes/Plans",
            normalize_lexical(&root).to_uppercase()
        );
        assert_eq!(
            plans_dir_relative(&root, &PlansDirReading::Read(Some(configured.clone()))),
            "Qontinui-Dev-Notes/Plans",
            "not created yet: the declared spelling is all there is"
        );
        std::fs::create_dir_all(root.join(HARNESS_PLANS_REPO_DIR).join("plans")).unwrap();
        assert_eq!(
            plans_dir_relative(&root, &PlansDirReading::Read(Some(configured))),
            "qontinui-dev-notes/plans"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `fold_lexical`: `.` dropped, `..` pops, a LEADING run of empty
    /// components preserved so a UNC path survives (any other empty component
    /// is a doubled separator and dropped), and a pop past the root cannot
    /// underflow.
    #[test]
    fn harness_fold_lexical_folds_dot_and_dotdot_only() {
        assert_eq!(fold_lexical("C:/root/./a/b"), "C:/root/a/b");
        assert_eq!(fold_lexical("C:/root/../evil/plans"), "C:/evil/plans");
        assert_eq!(fold_lexical("C:/root/a/../b"), "C:/root/b");
        assert_eq!(fold_lexical("C:/root"), "C:/root");
        // POSIX absolute: the head is the empty string before the leading `/`.
        assert_eq!(fold_lexical("/home/x/../y"), "/home/y");
        // UNC: the leading empty run is preserved, or the path silently
        // becomes a different (single-slash) one.
        assert_eq!(fold_lexical("//server/share/a/./b"), "//server/share/a/b");
        // Popping past the root must not underflow or panic.
        assert_eq!(fold_lexical("C:/../../x"), "C:/x");
        // A name that merely CONTAINS dots is not a dot component.
        assert_eq!(fold_lexical("C:/root/..hidden/a"), "C:/root/..hidden/a");
        assert_eq!(fold_lexical("C:/root/a.b/c"), "C:/root/a.b/c");
        // A doubled separator is ONE separator past the leading run, so a
        // stray `//` cannot publish a root-relative value starting with `/`.
        assert_eq!(fold_lexical("C:/root//a"), "C:/root/a");
        assert_eq!(fold_lexical("/home//x///y"), "/home/x/y");
        assert_eq!(fold_lexical("//server/share//a"), "//server/share/a");
        // After a drive letter, a doubled separator is not a UNC prefix.
        assert_eq!(fold_lexical("C://root/x"), "C:/root/x");
    }

    /// REGRESSION, the same defect with the link target INSIDE the root.
    ///
    /// The external-target case above is caught by the canonical compare
    /// failing outright. This one is not: the resolved path is still under the
    /// root, so a canonical-first reading happily renders it -- as the link
    /// TARGET's name. The setting still never changed, so the published value
    /// still must not, and the answer must stay the name the operator wrote.
    #[test]
    fn harness_plans_dir_relative_is_stable_across_an_intra_root_link() {
        let root = harness_root("plansdir-intralink");
        let real_notes = root.join("notes-checkout");
        std::fs::create_dir_all(&real_notes).unwrap();

        if !make_link(&root.join(HARNESS_PLANS_REPO_DIR), &real_notes, true) {
            eprintln!("skipping: this box cannot create symlinks or junctions");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }

        let configured = root
            .join(HARNESS_PLANS_REPO_DIR)
            .join("plans")
            .display()
            .to_string();
        let reading = PlansDirReading::Read(Some(configured));

        assert_eq!(
            plans_dir_relative(&root, &reading),
            "qontinui-dev-notes/plans",
            "an absent plans dir renders from the declared spelling"
        );

        std::fs::create_dir_all(real_notes.join("plans")).unwrap();
        assert_eq!(
            plans_dir_relative(&root, &reading),
            "qontinui-dev-notes/plans",
            "resolving THROUGH the link must not republish the target's name"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A hook file exactly as `install-repo-git-hooks.sh`'s shim arm leaves
    /// it: carrying the shim mark, and executable.
    fn write_managed_hook(path: &Path) {
        std::fs::write(
            path,
            format!("#!/usr/bin/env bash\n{REPO_HOOKS_SHIM_MARK}\n"),
        )
        .unwrap();
        set_executable(path);
    }

    fn set_executable(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = path;
    }

    /// `installer_repo_git_hooks`: every `(repo, hook_type)` the roster
    /// declares must be armed — a partially armed roster is not armed, and an
    /// empty or unreadable roster is `absent`, never a vacuous green.
    #[test]
    fn harness_repo_git_hooks_reads_every_roster_row() {
        // `git_hooks_dir` consults `$XDG_CONFIG_HOME` for a global
        // `core.hooksPath`, and a sibling test in this module points that
        // variable at a tree that declares one. Serialise against it, or this
        // test's "no hooksPath anywhere" premise is whatever ran last.
        let _env_lock = env_lock();
        let root = harness_root("repohooks");
        let _xdg_guard = XdgConfigHomeGuard::set(&root.join("_xdg"));
        let cfg = root.join(HARNESS_CONFIG_REPO_DIR);
        let scripts = cfg.join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        let roster = scripts.join("repo-git-hooks.json");

        let arm = |repo: &str, hook: &str| {
            let hooks = root.join(repo).join(".git").join("hooks");
            std::fs::create_dir_all(&hooks).unwrap();
            write_managed_hook(&hooks.join(hook));
        };
        let home = harness_home(&root);
        let probe = || repo_git_hooks_installed(&root, &cfg, Some(&home));

        // No roster at all — nothing declared, so nothing is proven armed.
        assert!(!probe(), "a missing roster is absent, not vacuously green");

        // An empty roster is the same fail-closed reading.
        std::fs::write(&roster, r#"{"hooks":[]}"#).unwrap();
        assert!(!probe(), "an empty roster is absent");

        // One declared row, not armed.
        std::fs::write(
            &roster,
            r#"{"hooks":[{"repo":"qontinui-runner","hook_type":"pre-push","config":".pre-commit-config.yaml"}]}"#,
        )
        .unwrap();
        assert!(!probe(), "a declared row with no hook file is absent");

        // The repo exists but the hook does not — still absent.
        std::fs::create_dir_all(root.join("qontinui-runner").join(".git").join("hooks")).unwrap();
        assert!(!probe(), "a cloned repo with no hook file is absent");

        // A hook file the installer did not write (hand-rolled, husky, …) is
        // its UNMANAGED, which its --check fails — so it is not `present`.
        let runner_hook = root
            .join("qontinui-runner")
            .join(".git")
            .join("hooks")
            .join("pre-push");
        std::fs::write(&runner_hook, "#!/bin/sh\nexit 0\n").unwrap();
        set_executable(&runner_hook);
        assert!(!probe(), "an unmanaged hook file is not armed");

        // pre-commit's generated hook is the installer's other managed mark.
        std::fs::write(
            &runner_hook,
            "#!/usr/bin/env bash\n# File generated by pre-commit: https://pre-commit.com\n",
        )
        .unwrap();
        set_executable(&runner_hook);
        assert!(probe(), "a pre-commit-generated hook is armed");

        // Armed by the shim.
        arm("qontinui-runner", "pre-push");
        assert!(probe(), "the one declared row is armed");

        // Git ignores a hook that is not executable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&runner_hook, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(!probe(), "a non-executable hook is not armed");
            set_executable(&runner_hook);
        }

        // A core.hooksPath pointing OUTSIDE the repo's git dir is the
        // installer's SKIPPED, even when a managed hook sits there.
        let outside = root.join("_shared_hooks");
        std::fs::create_dir_all(&outside).unwrap();
        write_managed_hook(&outside.join("pre-push"));
        let local_cfg = root.join("qontinui-runner").join(".git").join("config");
        std::fs::write(
            &local_cfg,
            format!("[core]\n\thooksPath = {}\n", normalize_lexical(&outside)),
        )
        .unwrap();
        assert!(
            !probe(),
            "a hooks dir outside the git common dir is not armed"
        );
        std::fs::remove_file(&local_cfg).unwrap();
        assert!(probe(), "back to the armed reading once hooksPath is gone");

        // Rows this collector refuses to join — each one fails closed.
        for bad in [
            r#"{"hooks":[{"repo":"../x","hook_type":"pre-push"}]}"#,
            r#"{"hooks":[{"repo":"/abs","hook_type":"pre-push"}]}"#,
            r#"{"hooks":[{"repo":"a/b","hook_type":"pre-push"}]}"#,
            r#"{"hooks":[{"repo":"","hook_type":"pre-push"}]}"#,
            r#"{"hooks":[{"repo":"C:foo","hook_type":"pre-push"}]}"#,
            r#"{"hooks":[{"repo":"qontinui-runner","hook_type":".."}]}"#,
            r#"{"hooks":[{"repo":"qontinui-runner"}]}"#,
        ] {
            std::fs::write(&roster, bad).unwrap();
            assert!(!probe(), "a refused or malformed row is absent: {bad}");
        }
        std::fs::write(
            &roster,
            r#"{"hooks":[{"repo":"qontinui-runner","hook_type":"pre-push"}]}"#,
        )
        .unwrap();
        assert!(probe(), "the valid roster reads armed again");

        // A roster row whose checkout is a LINKED WORKTREE: its hook lives in
        // the primary's common dir, reached through `gitdir:` + `commondir`.
        let main_git = root.join("_primary").join(".git");
        let wt_git = main_git.join("worktrees").join("x");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(main_git.join("hooks")).unwrap();
        let linked = root.join("qontinui-linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", normalize_lexical(&wt_git)),
        )
        .unwrap();
        std::fs::write(
            &roster,
            r#"{"hooks":[{"repo":"qontinui-linked","hook_type":"pre-push"}]}"#,
        )
        .unwrap();
        assert!(
            !probe(),
            "a linked worktree with no hook in the common dir is absent"
        );
        write_managed_hook(&main_git.join("hooks").join("pre-push"));
        assert!(probe(), "a linked worktree is armed through the common dir");

        // A SECOND declared row that is not armed takes the whole key down:
        // "armed" must mean the roster, not the first row of it.
        std::fs::write(
            &roster,
            r#"{"hooks":[{"repo":"qontinui-runner","hook_type":"pre-push"},{"repo":"qontinui-coord","hook_type":"pre-push"}]}"#,
        )
        .unwrap();
        assert!(!probe(), "one armed row of two is not armed");

        arm("qontinui-coord", "pre-push");
        assert!(probe(), "both rows armed");

        // Corrupt roster: fail closed rather than guessing.
        std::fs::write(&roster, "{not json").unwrap();
        assert!(!probe(), "an unparseable roster is absent");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The `config_root` parameter is WIRED: `installer_claude_accounts`
    /// reads `present` through the collector when the roster is really there.
    /// Every other harness test hands in `None`, so without this one that
    /// argument's path through `collect_harness_under` is never exercised.
    #[test]
    fn harness_installer_claude_accounts_present_through_the_collector() {
        let root = harness_root("accounts-wired");
        let config_root = root.join("_config");
        let runner_dir = config_root.join("com.qontinui.runner");
        std::fs::create_dir_all(&runner_dir).unwrap();
        let account_dir = root.join(".claude-work");
        std::fs::create_dir_all(&account_dir).unwrap();
        std::fs::write(
            runner_dir.join("claude-accounts.json"),
            serde_json::json!({
                "claude_config_dirs": [account_dir.display().to_string()],
            })
            .to_string(),
        )
        .unwrap();

        let section = collect_harness_under(
            &root,
            &PlansDirReading::Read(None),
            Some(&config_root),
            None,
            WorkspaceRootKind::Declared,
        );
        assert_eq!(
            harness_value(&section, "installer_claude_accounts"),
            "present"
        );

        // And it is the ROSTER that decides: a roster naming only a directory
        // that does not exist reads `absent` through the same wiring.
        std::fs::write(
            runner_dir.join("claude-accounts.json"),
            r#"{"claude_config_dirs":["/nope/does-not-exist"]}"#,
        )
        .unwrap();
        let section = collect_harness_under(
            &root,
            &PlansDirReading::Read(None),
            Some(&config_root),
            None,
            WorkspaceRootKind::Declared,
        );
        assert_eq!(
            harness_value(&section, "installer_claude_accounts"),
            "absent"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two names that normalize to one key: the winner (and so the digest) is
    /// the same whatever order pip listed them in.
    #[test]
    fn inventory_collision_winner_is_independent_of_input_order() {
        let a =
            r#"{"venv": false, "py": "3.12", "packages": {"Foo_Bar": "1.0", "foo-bar": "2.0"}}"#;
        let b =
            r#"{"venv": false, "py": "3.12", "packages": {"foo-bar": "2.0", "Foo_Bar": "1.0"}}"#;
        let ia = inventory_from_outcome(CaptureOutcome::Ok(a.to_string()));
        let ib = inventory_from_outcome(CaptureOutcome::Ok(b.to_string()));
        assert_eq!(ia.measured.as_ref().map(|m| m.1), Some(1));
        assert_eq!(ia.measured, ib.measured);
    }
}
