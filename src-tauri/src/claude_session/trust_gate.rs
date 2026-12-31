//! **Derive** workspace trust for a spawn target instead of minting it, and put
//! how strictly that derivation is enforced on the tenant's autonomy dial.
//!
//! Plan `2026-08-20-worktree-spawn-autonomy-and-trust-preconditions`, Phases 2
//! and 4. Phase 1 ([`super::spawn_preconditions`]) made the trust state
//! *nameable*; this module is where the verdict is finally **acted on**.
//!
//! ## The control being protected
//!
//! `hasTrustDialogAccepted` exists to make a human vouch for a directory before
//! that directory's `.claude/settings.json` hooks and `.mcp.json` servers are
//! allowed to auto-execute. [`super::workspace_trust`] writes that flag. Its
//! landed behaviour returns [`TrustOutcome::Trusted`] precisely when the flag
//! was *absent or false* — i.e. its normal path **creates** trust for a
//! directory nobody vouched for. That is ambient trust, and the plan names it as
//! the top risk:
//!
//! > if the three conjuncts ever get relaxed into "trust the path we are about
//! > to use", the control is gone.
//!
//! ## The three conjuncts
//!
//! A trust write is *derived* only when all three hold. Each removes one way the
//! write could become ambient:
//!
//! 1. **[`Conjunct::CoordWorktreeRow`]** — the target is a coord-allocated
//!    worktree, i.e. coord's own resource rather than an arbitrary path.
//! 2. **[`Conjunct::ParentRepoTrusted`]** — the worktree's parent repo ALREADY
//!    reads trusted for that account. Trust is **inherited, never created**.
//! 3. **[`Conjunct::ConfigDirPinned`]** — the write targets the exact
//!    `CLAUDE_CONFIG_DIR` the spawn will use, so the log cannot claim trust for
//!    an account the child never runs under.
//!
//! Conjunct 2 is the load-bearing one. It is what makes this a *derivation*: the
//! only trust this module can produce is trust a human already granted to the
//! enclosing repo, projected onto a worktree cut from it.
//!
//! ## Nothing is gated when nothing is minted
//!
//! [`decide`] short-circuits on [`TrustVerdict::Trusted`]. A spawn into a
//! directory that is *already* trusted mints nothing, so there is no derivation
//! to justify and nothing to block — in every dial position. This is what keeps
//! the strict arm safe: ordinary spawns into the workspace root, a canonical
//! checkout, or any repo an operator has vouched for are untouched. Only a
//! **mint** passes through the gate.
//!
//! ## Absence is UNKNOWN, never satisfied
//!
//! Every conjunct that cannot be evaluated returns [`ConjunctVerdict::Unknown`]
//! with a reason. An UNKNOWN conjunct is **not** a pass: [`Conjuncts::failing`]
//! counts it alongside an outright failure, because a conjunct that could not
//! run has not removed the way-to-ambient-trust it exists to remove.
//!
//! ## Phase 4 — the dial decides how strictly
//!
//! The strength of the gate is the tenant's `implement_tier`, read from coord's
//! `policy/security-and-autonomy` prompt document. See [`AutonomyTier`] and
//! [`posture_for`] for the mapping, and [`DialResolution`] for what each
//! degraded read yields. Shape deliberately mirrors
//! [`crate::agent_authorization`]: a TTL'd snapshot with a last-known-good
//! fallback, a pure decision core with no HTTP/clock/globals, and a stable
//! `rule` string on every verdict.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use serde::Serialize;
use tracing::{debug, info, warn};

use super::spawn_preconditions::TrustVerdict;
use super::workspace_trust::{self, TrustOutcome};

// =============================================================================
// Phase 4 — the autonomy dial
// =============================================================================

/// The coord prompt document carrying the dial, and the clause key inside it.
///
/// Mirrors `qontinui-coord`'s `prompt_documents::AUTONOMY_DIAL_DOCUMENT` /
/// `AUTONOMY_DIAL_KEY`. The duplication is across a repo boundary: coord parses
/// the dial for the MCP `initialize` preamble it sends to a *Claude session*,
/// and the runner is a different consumer, so it reads the document body itself.
///
/// The parser below is a deliberate line-for-line mirror of coord's
/// `parse_autonomy_dial` so the two cannot disagree about what the tenant said.
/// **That is the whole justification, and it stands on its own** — a mirror is
/// the right shape whether or not some other surface also parses the dial.
///
/// An earlier revision of this comment additionally claimed coord "serves no
/// parsed form on any HTTP route". That was a source read of
/// `prompt_documents.rs`, not a route census, and a `coord-route-census.sh`
/// run on 2026-09-06 returned `routes=UNKNOWN` (a source could not be read
/// completely), which settles the question in neither direction. The claim is
/// withdrawn rather than restated: it was never load-bearing for the decision
/// above, and an unverified capability negative in a comment outlives the
/// session that guessed it.
const DIAL_DOCUMENT: &str = "/coord/agent-prompt-documents/policy/security-and-autonomy";
const DIAL_KEY: &str = "implement_tier:";

/// The autonomy tiers, TIGHTEST first — the same vocabulary and the same
/// ordering coord pins in `AUTONOMY_TIERS_TIGHTEST_FIRST`. A value outside this
/// set is [`DialParse::Unrecognised`], never coerced to a neighbour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutonomyTier {
    AskFirst,
    DraftRequired,
    Proceed,
}

impl AutonomyTier {
    pub fn as_wire(self) -> &'static str {
        match self {
            AutonomyTier::AskFirst => "ask-first",
            AutonomyTier::DraftRequired => "draft-required",
            AutonomyTier::Proceed => "proceed",
        }
    }

    fn from_wire(s: &str) -> Option<Self> {
        match s {
            "ask-first" => Some(AutonomyTier::AskFirst),
            "draft-required" => Some(AutonomyTier::DraftRequired),
            "proceed" => Some(AutonomyTier::Proceed),
            _ => None,
        }
    }
}

/// The three distinct outcomes of reading `implement_tier` out of a body —
/// coord's [`DialParse`] shape, kept distinct for the same reason: collapsing
/// "no dial line", "an empty value" and "a value we do not recognise" into one
/// `None` turns a suppressed parse failure into a confident verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialParse {
    Present(AutonomyTier),
    /// An `implement_tier:` line EXISTS but its value is not a known tier.
    /// Carries the raw value (empty string when the line had no value).
    Unrecognised(String),
    /// No `implement_tier:` line anywhere in the body.
    Absent,
}

/// Extract `implement_tier` from a `security-and-autonomy` body.
///
/// Line-based, not a regex, for coord's reason: the clause is authored as an
/// indented `implement_tier: <value>` line, and the surrounding prose names all
/// three tiers, so a looser parser would start "finding" tiers in the prose.
pub fn parse_autonomy_dial(body: &str) -> DialParse {
    for line in body.lines() {
        let Some(rest) = line.trim().strip_prefix(DIAL_KEY) else {
            continue;
        };
        // Only the FIRST token: the prose after the clause discusses the other
        // tiers, and a greedy read would splice them into the value.
        let value = rest.trim().split_whitespace().next().unwrap_or_default();
        let value = value.trim_matches(|c: char| c == '`' || c == '"' || c == '\'');
        if value.is_empty() {
            return DialParse::Unrecognised(String::new());
        }
        return match AutonomyTier::from_wire(value) {
            Some(t) => DialParse::Present(t),
            None => DialParse::Unrecognised(value.to_string()),
        };
    }
    DialParse::Absent
}

/// What the dial resolver managed to obtain. Every arm that is not a tier says
/// WHY, and the two "no tenant" / "read failed" cases are deliberately NOT
/// collapsed — that is the absence-is-not-zero error this whole plan is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "dial", rename_all = "snake_case")]
pub enum DialResolution {
    /// A snapshot within [`DIAL_TTL`].
    Fresh { tier: AutonomyTier },
    /// The refresh failed, but a last-known-good snapshot younger than
    /// [`MAX_DIAL_AGE`] is in hand. Decides, flagged with its age.
    Stale { tier: AutonomyTier, age_secs: u64 },
    /// The document was read and carries an `implement_tier:` line we do not
    /// recognise. UNKNOWN — never coerced to a tier.
    Unrecognised { raw: String },
    /// The document was read and carries no `implement_tier:` line at all.
    Absent,
    /// The document could not be read (transport, non-2xx, decode) and no usable
    /// snapshot is held.
    Unresolved { error: String },
    /// This runner holds no device JWT, so it has no coord tenant and there is
    /// **no recorded preference to honour**. Distinct from [`Self::Unresolved`]
    /// on purpose — mirrors [`crate::agent_authorization`]'s `Unpaired` arm.
    Unpaired,
    /// An operator override was set. Named so a log can never present a forced
    /// tier as the tenant's own.
    Override { tier: AutonomyTier },
}

/// How strictly a failing conjunct is enforced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnforcementPosture {
    /// Today's landed behaviour: write trust best-effort, always spawn. The
    /// derivation is still computed and logged — the audit trail is the whole
    /// deliverable at this posture.
    Report,
    /// A failing or UNKNOWN conjunct **withholds the trust write**. The spawn
    /// still happens; it may face the dialog or silently lose the workspace's
    /// hooks and MCP servers, which is the visible, degraded outcome.
    Withhold,
    /// A failing or UNKNOWN conjunct yields `spawn_blocked`: no trust write and
    /// no spawn.
    Block,
}

/// The dial → posture mapping. Pure, and the single place the two vocabularies
/// meet.
///
/// * `proceed` — the tenant has said security-surface work proceeds and is
///   reported. Preserve the landed behaviour exactly, and report.
/// * `draft-required` — the tenant wants security-surface work attenuated and
///   visible rather than blocked. Withholding the mint is the attenuation: the
///   work happens, the ambient-trust grant does not.
/// * `ask-first` — the tenant wants an operator decision before security-surface
///   work. A mint nobody vouched for is exactly that, so it blocks.
///
/// ## The three degraded arms are NOT one arm
///
/// [`DialResolution::Absent`] and [`DialResolution::Unrecognised`] are **the
/// dial's own absence**: coord answered, and the tenant's document either
/// carries no `implement_tier:` line or carries one nobody can read. That is a
/// stable statement about the served document, it will not self-heal, and the
/// plan is explicit — UNKNOWN reads as the most conservative posture, which is
/// [`EnforcementPosture::Block`]. The cost is bounded by [`decide`]'s
/// short-circuit: an already-trusted target mints nothing and is never blocked,
/// so this only bites a spawn that would otherwise have created trust for an
/// unvouched directory under a tenant that states no preference at all.
///
/// [`DialResolution::Unresolved`] is a **failed read**, which says nothing about
/// the dial. It gets [`EnforcementPosture::Withhold`], and the split is
/// deliberate rather than a relaxation:
///
/// * `Withhold` is already strictly MORE conservative than the landed
///   behaviour — it never mints. The control this whole plan protects is "do
///   not create trust for a directory nobody vouched for", and withholding
///   honours it completely.
/// * `Block` would let a coord outage — or a cold cache on a runner that has
///   simply not made its first read yet — stop every underived spawn on the
///   fleet. That is [`crate::agent_authorization`]'s explicit posture: *"a coord
///   outage must not break the fleet"*, and it is a likelier and larger failure
///   than the one blocking would prevent.
/// * The headless spawn paths run `claude --print`, which does not HANG on an
///   untrusted workspace — it silently drops the workspace's hooks and MCP
///   servers (`super::workspace_trust`). So a withheld spawn degrades visibly
///   instead of stalling, which is the failure the plan's "never a spawn that
///   will hang" clause is about. **That premise holds only for a `--print`
///   child.** An interactive PTY child DOES hang, so on that surface a
///   `Withhold` is promoted to a refusal — [`promote_for_surface`], keyed by
///   [`SpawnSurface`] — rather than the posture being changed here, because
///   the posture is a fact about the DIAL and the hang is a fact about the
///   SURFACE.
///
/// [`DialResolution::Unpaired`] is a third thing again. An unpaired runner has
/// no coord tenant, so there is no preference to honour; anything but
/// [`EnforcementPosture::Report`] would *invent* one and would change local
/// autonomy on an offline box for no stated reason. Same category as
/// [`crate::agent_authorization`]'s `Unpaired → Allow`.
pub fn posture_for(dial: &DialResolution) -> (EnforcementPosture, &'static str) {
    match dial {
        DialResolution::Fresh { tier } => (posture_for_tier(*tier), "dial-fresh"),
        DialResolution::Stale { tier, .. } => (posture_for_tier(*tier), "dial-stale-lkg"),
        DialResolution::Override { tier } => (posture_for_tier(*tier), "dial-operator-override"),
        DialResolution::Unrecognised { .. } => (EnforcementPosture::Block, "dial-unrecognised"),
        DialResolution::Absent => (EnforcementPosture::Block, "dial-absent"),
        DialResolution::Unresolved { .. } => (EnforcementPosture::Withhold, "dial-unresolved-read"),
        DialResolution::Unpaired => (EnforcementPosture::Report, "dial-unpaired-no-tenant"),
    }
}

fn posture_for_tier(tier: AutonomyTier) -> EnforcementPosture {
    match tier {
        AutonomyTier::Proceed => EnforcementPosture::Report,
        AutonomyTier::DraftRequired => EnforcementPosture::Withhold,
        AutonomyTier::AskFirst => EnforcementPosture::Block,
    }
}

/// Operator override for the dial, for testing the flip on a box and for the
/// break-glass case. Announced on every decision it changes (see
/// [`DialResolution::Override`]); there is no quiet override.
const DIAL_OVERRIDE_ENV: &str = "QONTINUI_TRUST_GATE_TIER";

/// How long a successfully-read dial counts as fresh. Same order as
/// [`crate::agent_authorization::REGISTRY_CACHE_TTL`]: an operator flipping the
/// tier sees it take effect on the fleet inside about a minute.
const DIAL_TTL: Duration = Duration::from_secs(90);

/// Hard ceiling on a last-known-good dial. Past this the cold matrix applies —
/// without a cap, a permanently-failing read would honour a snapshot from days
/// ago forever, silently ignoring a tier the operator has since tightened.
const MAX_DIAL_AGE: Duration = Duration::from_secs(12 * 60 * 60);

/// After a failed read, how long before another spawn re-attempts the HTTP call.
const DIAL_ERROR_BACKOFF: Duration = Duration::from_secs(15);

/// Per-attempt timeout. This sits in front of spawns; a dial read has no
/// business costing seconds.
const DIAL_TIMEOUT: Duration = Duration::from_secs(3);

/// Ceiling on ONE allocation-ledger fetch. Longer than [`DIAL_TIMEOUT`] because
/// the response is the whole fleet's worktree census (~1.5k rows on this fleet,
/// one fetch per [`DIAL_TTL`]), and still far short of the 15s the survey's own
/// client allows — that budget is sized for an operator waiting on a report, not
/// for a gate in front of a spawn.
const LEDGER_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a PARTIAL allocation index (the cursor walk stopped before coord's
/// last page) counts as fresh — much shorter than [`DIAL_TTL`], which is what a
/// COMPLETE index gets.
///
/// Why short: a miss in a partial index answers `Unavailable`, so while one is
/// cached every spawn whose row sat on an unread page loses coord's answer and
/// falls back to local evidence. Holding that degraded answer for the full
/// 90 s would keep the gate blind long after the ledger could have been walked
/// to its end. Why not zero: the walk costs up to [`LEDGER_TIMEOUT`] in front
/// of a spawn, so a burst of spawns must not each pay it. 15 s is three walk
/// budgets and equal to [`DIAL_ERROR_BACKOFF`] — the same cadence the gate
/// already retries a failed read at, which is what a partial walk is: a read
/// that did not finish.
const PARTIAL_INDEX_TTL: Duration = Duration::from_secs(15);

/// How old a COMPLETE cached index may be and still be preferred over a freshly
/// fetched PARTIAL one.
///
/// The two are wrong in different ways. A complete index `N` seconds old lacks
/// only the allocations coord made in those `N` seconds — and a new worktree
/// missing from it reads `NoRow`, which [`decide_worktree_conjunct`] already
/// reconciles against the local layout. A partial index lacks an ARBITRARY
/// slice of the ledger, however old. So for a few refresh cycles the complete
/// one is the better answer; past this its staleness is unbounded and the fresh
/// partial wins. Five minutes is a few [`DIAL_TTL`]s — enough to ride out a
/// transiently slow ledger — and far inside [`MAX_DIAL_AGE`].
const COMPLETE_INDEX_PREFERRED_AGE: Duration = Duration::from_secs(5 * 60);

struct DialCache {
    tier: Option<AutonomyTier>,
    fetched_at: Option<Instant>,
    last_attempt: Option<Instant>,
    last_error: Option<String>,
    /// The last non-tier PARSE outcome, kept so a served-but-unreadable clause
    /// stays distinguishable from a failed read.
    last_parse: Option<DialParse>,
}

static DIAL: Lazy<Mutex<DialCache>> = Lazy::new(|| {
    Mutex::new(DialCache {
        tier: None,
        fetched_at: None,
        last_attempt: None,
        last_error: None,
        last_parse: None,
    })
});

/// Read the operator override, if any. `None` when unset or unparseable — an
/// unparseable override is IGNORED rather than silently tightening or loosening
/// the gate, and it is logged.
fn dial_override() -> Option<AutonomyTier> {
    let raw = std::env::var(DIAL_OVERRIDE_ENV).ok()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    match AutonomyTier::from_wire(raw) {
        Some(t) => Some(t),
        None => {
            warn!(
                value = %raw,
                "{DIAL_OVERRIDE_ENV} is not one of ask-first|draft-required|proceed; ignoring it \
                 and reading the tenant dial"
            );
            None
        }
    }
}

/// Whatever the dial cache holds RIGHT NOW, without touching the network.
///
/// The synchronous door, for the spawn surfaces that cannot await (the PTY
/// seam, the inline-session builders). It never blocks and never fetches — the
/// same posture [`crate::mcp::fleet_policy_poller`]'s caches take for exactly
/// this reason.
pub fn peek_dial() -> DialResolution {
    if let Some(tier) = dial_override() {
        return DialResolution::Override { tier };
    }
    // Checked here as well as in [`resolve_dial`]: without it an unpaired runner
    // would read `Unresolved` from an empty cache and take the most-conservative
    // posture, which is the exact collapse of "no tenant" into "read failed"
    // that the two arms exist to keep apart.
    if crate::auth::device_bearer().is_none() {
        return DialResolution::Unpaired;
    }
    let resolution = {
        let guard = match DIAL.lock() {
            Ok(g) => g,
            // A poisoned lock is a read we cannot make. UNKNOWN, not a tier.
            Err(_) => {
                return DialResolution::Unresolved {
                    error: "dial cache lock poisoned".to_string(),
                }
            }
        };
        snapshot_resolution(&guard)
    };
    // Self-heal a COLD cache. This door cannot await, so it answers honestly
    // from whatever is held — but a runner whose async spawn path has not run
    // yet would otherwise stay cold forever and take the conservative posture on
    // every sync spawn. Detached, so the caller pays nothing; the NEXT spawn
    // sees the answer. Never fires when a snapshot already decided, so a healthy
    // runner makes no extra request.
    if matches!(resolution, DialResolution::Unresolved { .. }) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async {
                let _ = resolve_dial().await;
            });
        }
    }
    resolution
}

fn snapshot_resolution(cache: &DialCache) -> DialResolution {
    match (cache.tier, cache.fetched_at) {
        (Some(tier), Some(at)) => {
            let age = at.elapsed();
            if age <= DIAL_TTL {
                DialResolution::Fresh { tier }
            } else if age <= MAX_DIAL_AGE {
                DialResolution::Stale {
                    tier,
                    age_secs: age.as_secs(),
                }
            } else {
                DialResolution::Unresolved {
                    error: format!(
                        "last-known-good dial is {}s old, past the {}s ceiling",
                        age.as_secs(),
                        MAX_DIAL_AGE.as_secs()
                    ),
                }
            }
        }
        _ => match &cache.last_parse {
            Some(DialParse::Unrecognised(raw)) => DialResolution::Unrecognised { raw: raw.clone() },
            Some(DialParse::Absent) => DialResolution::Absent,
            _ => DialResolution::Unresolved {
                error: cache
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "the dial has never been read on this runner".to_string()),
            },
        },
    }
}

/// Resolve the tenant's dial, refreshing at most once per [`DIAL_TTL`] and, on
/// failure, at most once per [`DIAL_ERROR_BACKOFF`].
pub async fn resolve_dial() -> DialResolution {
    if let Some(tier) = dial_override() {
        return DialResolution::Override { tier };
    }

    // An unpaired runner has no tenant, so there is no document to read and no
    // preference to honour. Checked BEFORE the cache so a runner that unpairs
    // stops honouring a snapshot minted under a tenant it no longer belongs to.
    if crate::auth::device_bearer().is_none() {
        return DialResolution::Unpaired;
    }

    let should_fetch = {
        match DIAL.lock() {
            Ok(g) => match (g.fetched_at, g.last_attempt) {
                (Some(at), _) if at.elapsed() <= DIAL_TTL => false,
                (_, Some(last)) if last.elapsed() <= DIAL_ERROR_BACKOFF => false,
                _ => true,
            },
            Err(_) => false,
        }
    };

    if should_fetch {
        let outcome = fetch_dial().await;
        if let Ok(mut g) = DIAL.lock() {
            g.last_attempt = Some(Instant::now());
            match outcome {
                Ok(parse) => {
                    g.last_parse = Some(parse.clone());
                    g.last_error = None;
                    if let DialParse::Present(tier) = parse {
                        let changed = g.tier != Some(tier);
                        g.tier = Some(tier);
                        g.fetched_at = Some(Instant::now());
                        if changed {
                            info!(
                                tier = tier.as_wire(),
                                "trust gate: tenant autonomy dial resolved"
                            );
                        }
                    } else {
                        // A served-but-unreadable clause must not keep a stale
                        // tier alive: the tenant edited the document and what it
                        // now says is UNKNOWN.
                        g.tier = None;
                        g.fetched_at = None;
                    }
                }
                Err(e) => {
                    g.last_error = Some(e);
                }
            }
        }
    }

    match DIAL.lock() {
        Ok(g) => snapshot_resolution(&g),
        Err(_) => DialResolution::Unresolved {
            error: "dial cache lock poisoned".to_string(),
        },
    }
}

/// Warm the dial cache from an async context so a SYNC door that runs next
/// decides on the tenant's word rather than on a cold cache.
///
/// [`peek_dial`] cannot fetch, so the first sync-gated spawn after a runner
/// start would otherwise read [`DialResolution::Unresolved`] and take the
/// `Withhold` posture — which on an interactive PTY spawn can be a refusal for a
/// worktree that is not trusted yet. Every async caller that pins the account of
/// a PTY it is about to open (`TrustArm::Pinned`) calls this first, and the
/// resume seam takes the [`DialRead`] it returns. It costs nothing when the
/// snapshot is fresh and is bounded by [`DIAL_TIMEOUT`] when it is not, so it
/// belongs BEFORE the unattended spawn gate, which releases a spawn that should
/// then open at once. The resolution itself is discarded on purpose: the sync
/// door re-reads the cache this call just filled, so there is one decision,
/// made in one place.
pub async fn warm_dial() -> DialRead {
    let _ = resolve_dial().await;
    DialRead(())
}

/// Shows that [`warm_dial`] ran: nothing else makes one. `spawn_resumed_pane` and
/// `prepare_migration` (`terminal/account_migration.rs`) are synchronous and ask
/// their callers for it, so a new caller of theirs cannot forget the read.
#[derive(Debug, Clone, Copy)]
pub struct DialRead(());

/// One dial read against coord's AGENT door (never the operator door, which
/// 403s a device JWT).
async fn fetch_dial() -> Result<DialParse, String> {
    let base = match qontinui_runner_lib::profiles::connected_coord_base() {
        Some(b) => b,
        None => match std::env::var("COORD_HTTP_URL") {
            Ok(v) if !v.trim().is_empty() => v.trim().trim_end_matches('/').to_string(),
            _ => return Err("no coord base resolved".to_string()),
        },
    };
    let url = format!("{}{DIAL_DOCUMENT}", base.trim_end_matches('/'));
    let client = crate::coord_http::coord_client().ok_or("no shared coord HTTP client")?;
    // coord-tenant-scope(device): a READ of this device's own tenant's policy
    // document. It persists nothing and owns no row, so the default device
    // binding is the subject — presenting any other credential would answer
    // about the wrong tenant.
    let resp = crate::auth::attach_device_auth(client.get(&url))
        .timeout(DIAL_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("coord returned {status} for GET {url}"));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("decode dial document: {e}"))?;
    // Reuse the SETTLED row-envelope reader rather than hand-rolling a second
    // one: it unwraps `{"document":{…}}` or a flat row, trims, and treats an
    // empty body as absent. `policy_context` reads the same router through it.
    let text = crate::mcp::continuation_verdict::rules_from_doc_body(&body)
        .ok_or_else(|| "dial document carried no `body` string".to_string())?;
    Ok(parse_autonomy_dial(&text))
}

// =============================================================================
// Phase 2 — the three conjuncts
// =============================================================================

/// The conjuncts, in the plan's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Conjunct {
    /// The target has a `coord.agent_worktrees` row — coord's resource, not an
    /// arbitrary path.
    CoordWorktreeRow,
    /// The parent repo already reads trusted for that account.
    ParentRepoTrusted,
    /// The write targets the exact `CLAUDE_CONFIG_DIR` the spawn will use.
    ConfigDirPinned,
}

impl Conjunct {
    pub fn as_str(self) -> &'static str {
        match self {
            Conjunct::CoordWorktreeRow => "coord_worktree_row",
            Conjunct::ParentRepoTrusted => "parent_repo_trusted",
            Conjunct::ConfigDirPinned => "config_dir_pinned",
        }
    }
}

/// One conjunct's answer. **Never a bare bool** — an unevaluated conjunct is
/// UNKNOWN, and UNKNOWN is not a pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum ConjunctVerdict {
    /// Satisfied, and `decided_by` names WHICH evidence decided it — a coord row
    /// and a local layout inference are not the same strength of answer, and the
    /// audit trail has to be able to tell them apart.
    Satisfied {
        decided_by: &'static str,
        detail: String,
    },
    Failed {
        decided_by: &'static str,
        detail: String,
    },
    /// The conjunct could not be evaluated. Always carries why.
    Unknown { reason: String },
}

impl ConjunctVerdict {
    pub fn label(&self) -> &'static str {
        match self {
            ConjunctVerdict::Satisfied { .. } => "satisfied",
            ConjunctVerdict::Failed { .. } => "failed",
            ConjunctVerdict::Unknown { .. } => "unknown",
        }
    }

    /// True ONLY for [`Self::Satisfied`]. Named so no call site can read an
    /// `Unknown` as a pass by accident.
    pub fn is_satisfied(&self) -> bool {
        matches!(self, ConjunctVerdict::Satisfied { .. })
    }

    fn decided_by(&self) -> &'static str {
        match self {
            ConjunctVerdict::Satisfied { decided_by, .. }
            | ConjunctVerdict::Failed { decided_by, .. } => decided_by,
            ConjunctVerdict::Unknown { .. } => "unevaluated",
        }
    }

    fn detail(&self) -> String {
        match self {
            ConjunctVerdict::Satisfied { detail, .. } | ConjunctVerdict::Failed { detail, .. } => {
                detail.clone()
            }
            ConjunctVerdict::Unknown { reason } => reason.clone(),
        }
    }
}

/// All three conjuncts, with the derivation attached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Conjuncts {
    pub coord_worktree_row: ConjunctVerdict,
    pub parent_repo_trusted: ConjunctVerdict,
    pub config_dir_pinned: ConjunctVerdict,
}

impl Conjuncts {
    pub fn all_satisfied(&self) -> bool {
        self.coord_worktree_row.is_satisfied()
            && self.parent_repo_trusted.is_satisfied()
            && self.config_dir_pinned.is_satisfied()
    }

    /// The conjuncts that did NOT pass — failures and UNKNOWNs alike.
    pub fn failing(&self) -> Vec<(Conjunct, &ConjunctVerdict)> {
        [
            (Conjunct::CoordWorktreeRow, &self.coord_worktree_row),
            (Conjunct::ParentRepoTrusted, &self.parent_repo_trusted),
            (Conjunct::ConfigDirPinned, &self.config_dir_pinned),
        ]
        .into_iter()
        .filter(|(_, v)| !v.is_satisfied())
        .collect()
    }

    /// One line naming every conjunct, its verdict, and how it was decided —
    /// the plan's explicit requirement that the audit trail answer "why is this
    /// directory trusted?".
    pub fn derivation(&self) -> String {
        [
            (Conjunct::CoordWorktreeRow, &self.coord_worktree_row),
            (Conjunct::ParentRepoTrusted, &self.parent_repo_trusted),
            (Conjunct::ConfigDirPinned, &self.config_dir_pinned),
        ]
        .into_iter()
        .map(|(c, v)| {
            format!(
                "{}={} by {} ({})",
                c.as_str(),
                v.label(),
                v.decided_by(),
                v.detail()
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
    }
}

// ---------------------------------------------------------------------------
// Conjunct 1 — is this coord's worktree?
// ---------------------------------------------------------------------------

/// What coord's allocation ledger said about the spawn target's path.
///
/// Injected into [`derive_conjuncts`] rather than fetched there, so every arm —
/// including the one where coord never answered — is testable without a
/// network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordRowLookup {
    /// A path-keyed `coord.agent_worktrees` row exists. `session_id` is the
    /// allocating session, carried for the audit line.
    Matched { session_id: String },
    /// coord answered and holds no path-keyed row for this target.
    NoRow,
    /// coord could not be asked (unreachable, unpaired, no async context here).
    /// **Not** a "no row" — absence of an answer is UNKNOWN.
    Unavailable { reason: String },
}

/// What the local filesystem says about the target's shape, independent of
/// coord.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalWorktreeShape {
    /// A linked git worktree (its `.git` is a FILE) sitting under one of this
    /// machine's agent-worktree roots. `parent` is the primary checkout its
    /// gitdir points back at; `root` names which agent-worktree root matched.
    UnderAgentWorktreeRoot { parent: PathBuf, root: String },
    /// A linked git worktree, but NOT under an agent-worktree root — a
    /// hand-rolled `git worktree add`, which coord does not own.
    LinkedWorktreeElsewhere { parent: PathBuf },
    /// Not a linked worktree at all: a primary checkout (its `.git` is a
    /// directory) or a plain directory. Definitive.
    NotALinkedWorktree,
    /// The shape could not be established (unreadable `.git` file, unresolvable
    /// workspace root, an unparseable `gitdir:` line).
    Undetermined { reason: String },
}

/// Decide conjunct 1 from coord's answer and the local shape.
///
/// The ladder, and why each rung reads the way it does:
///
/// 1. A coord row is the direct answer to "is this coord's resource?".
/// 2. With no coord answer, a linked worktree under an agent-worktree root is
///    **locally observable evidence** of an allocation — weaker, and LABELLED
///    so, because a hand-rolled `git worktree add` under that root would also
///    match. It is admitted rather than refused because refusing would make a
///    coord outage indistinguishable from an attack, and the other two conjuncts
///    still gate the write.
/// 3. Coord says no row AND the target is definitively not a linked worktree →
///    `Failed`. Both sources agree.
/// 4. Coord says no row while the target IS a linked worktree somewhere →
///    `Unknown`, and this arm is load-bearing rather than defensive. The door
///    behind [`CoordRowLookup`] is `GET /coord/sessions/worktrees`, which JOINS
///    `coord.sessions` — it is not a raw ledger reader, and it was measured
///    answering `count: 0` on a box holding 250 working trees (Phase 5 of this
///    plan, 2026-09-06). A `NoRow` from it is therefore NOT evidence that no
///    `coord.agent_worktrees` row exists, so a `Failed` here would be a
///    confident wrong answer about the very thing the conjunct asks.
/// 5. Nothing could be established → `Unknown`.
pub fn decide_worktree_conjunct(
    coord: &CoordRowLookup,
    local: &LocalWorktreeShape,
) -> ConjunctVerdict {
    match (coord, local) {
        (CoordRowLookup::Matched { session_id }, _) => ConjunctVerdict::Satisfied {
            decided_by: "coord_allocation_row",
            detail: format!("coord.agent_worktrees row allocated by session {session_id}"),
        },
        // coord answered "no row", and the local shape agrees this is not an
        // allocated worktree at all.
        (CoordRowLookup::NoRow, LocalWorktreeShape::NotALinkedWorktree) => {
            ConjunctVerdict::Failed {
                decided_by: "coord_allocation_row",
                detail: "coord holds no allocation row and the target is not a linked git worktree"
                    .to_string(),
            }
        }
        (CoordRowLookup::NoRow, LocalWorktreeShape::LinkedWorktreeElsewhere { parent }) => {
            ConjunctVerdict::Failed {
                decided_by: "coord_allocation_row",
                detail: format!(
                    "coord holds no allocation row; a hand-rolled linked worktree of {} is not \
                     coord's resource",
                    parent.display()
                ),
            }
        }
        // coord says no row, but the target IS under an agent-worktree root. The
        // two disagree; a confident `Failed` would be a wrong answer, and a
        // confident `Satisfied` would ignore coord.
        (CoordRowLookup::NoRow, LocalWorktreeShape::UnderAgentWorktreeRoot { root, .. }) => {
            ConjunctVerdict::Unknown {
                reason: format!(
                    "coord holds no path-keyed allocation row, but the target sits under the \
                     agent-worktree root {root} — the ledger path may be spelled differently"
                ),
            }
        }
        (CoordRowLookup::NoRow, LocalWorktreeShape::Undetermined { reason }) => {
            ConjunctVerdict::Unknown {
                reason: format!(
                    "coord holds no allocation row and the local shape is UNKNOWN: {reason}"
                ),
            }
        }
        // No coord answer: fall to locally observable evidence, labelled.
        (
            CoordRowLookup::Unavailable { reason },
            LocalWorktreeShape::UnderAgentWorktreeRoot { parent, root },
        ) => ConjunctVerdict::Satisfied {
            decided_by: "local_worktree_layout",
            detail: format!(
                "coord unavailable ({reason}); the target is a linked git worktree of {} under \
                 the agent-worktree root {root}",
                parent.display()
            ),
        },
        (CoordRowLookup::Unavailable { reason }, LocalWorktreeShape::NotALinkedWorktree) => {
            ConjunctVerdict::Failed {
                decided_by: "local_worktree_layout",
                detail: format!(
                    "coord unavailable ({reason}); the target is not a linked git worktree, so it \
                     cannot be an allocated one"
                ),
            }
        }
        (
            CoordRowLookup::Unavailable { reason },
            LocalWorktreeShape::LinkedWorktreeElsewhere { parent },
        ) => ConjunctVerdict::Unknown {
            reason: format!(
                "coord unavailable ({reason}); the target is a linked worktree of {} outside every \
                 agent-worktree root, so whether coord allocated it is UNKNOWN",
                parent.display()
            ),
        },
        (
            CoordRowLookup::Unavailable { reason },
            LocalWorktreeShape::Undetermined { reason: r2 },
        ) => ConjunctVerdict::Unknown {
            reason: format!("coord unavailable ({reason}); local shape UNKNOWN: {r2}"),
        },
    }
}

/// Read the `.git` entry at `dir` and classify the target's shape.
///
/// **Depth-agnostic on purpose.** Measured on the operator box 2026-09-06:
/// 223 allocated trees sit at `<root>/<agent-id>/<repo>` and **24 sit a level
/// deeper** at `<root>/<agent-id>/<owner>/<repo>`. A shape check that assumed
/// the two-segment layout — as
/// [`crate::agent_worktree::canonical_paths::allocated_worktree_for_path`] does
/// — would report `NotALinkedWorktree` for those 24 and mint no trust for them.
/// The test here is containment under a root plus the `.git`-is-a-file fact,
/// neither of which cares about depth.
pub fn local_worktree_shape(dir: &Path, roots: &[(String, PathBuf)]) -> LocalWorktreeShape {
    // Classify the enclosing GIT ROOT, not the literal cwd. A spawn into
    // `<worktree>/src-tauri/src` has no `.git` of its own, and reading that as
    // "not a linked worktree" would fail conjunct 1 for every subdirectory spawn
    // — while `project_key` (which decides the trust KEY) walks to the same root.
    // The two must agree about which directory is under discussion.
    let dir = &judged_tree(dir);
    let git = dir.join(".git");
    let meta = match std::fs::metadata(&git) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return LocalWorktreeShape::NotALinkedWorktree
        }
        Err(e) => {
            return LocalWorktreeShape::Undetermined {
                reason: format!("could not stat {}: {e}", git.display()),
            }
        }
    };
    if meta.is_dir() {
        // A primary checkout. Definitive.
        return LocalWorktreeShape::NotALinkedWorktree;
    }
    let raw = match workspace_trust::read_git_link(&git) {
        Ok(r) => r,
        Err(e) => {
            return LocalWorktreeShape::Undetermined {
                reason: format!("could not read {}: {e}", git.display()),
            }
        }
    };
    let Some(parent) = primary_checkout_from_gitdir(&raw) else {
        return LocalWorktreeShape::Undetermined {
            reason: format!(
                "{} carries no parseable `gitdir: <primary>/.git/worktrees/<name>` line",
                git.display()
            ),
        };
    };
    for (label, root) in roots {
        if path_is_within(dir, root) {
            return LocalWorktreeShape::UnderAgentWorktreeRoot {
                parent,
                root: label.clone(),
            };
        }
    }
    LocalWorktreeShape::LinkedWorktreeElsewhere { parent }
}

/// The tree conjunct 1 speaks of: the git root of the directory `dir` RESOLVES
/// to, or that directory itself outside any repository. The trust key names the
/// same one ([`workspace_trust::project_key`]); a root found by walking up the
/// path as written can be another tree's.
///
/// Spelled as `dir` spells it where that names the same tree, because coord's
/// ledger may record that spelling. A `dir` that does not resolve has no key
/// and is taken as written.
fn judged_tree(dir: &Path) -> PathBuf {
    let spelled = workspace_trust::git_root(dir).unwrap_or_else(|| dir.to_path_buf());
    let Ok(resolved) = std::fs::canonicalize(dir) else {
        return spelled;
    };
    let tree = workspace_trust::git_root(&resolved).unwrap_or(resolved);
    if std::fs::canonicalize(&spelled).is_ok_and(|spelled| spelled == tree) {
        spelled
    } else {
        tree
    }
}

/// Does `dir` lie in a linked worktree beneath one of `roots`? `Err` says why
/// not.
///
/// For the terminal seam's scope fence (`terminal::manager`), and stricter than
/// [`local_worktree_shape`], which goes by the text of a `.git` file. At the
/// `proceed` dial the gate grants even where its conjuncts fail, so on that seam
/// the fence alone bounds what is trusted: the tree, and with it the primary
/// checkout it is linked to ([`mints_primary_checkout_trust`]), wherever that
/// lies. Hence:
///
/// - the tree's `.git` is a file of its own, not a link to another tree's;
/// - git's link holds from both ends ([`verified_primary_checkout`]), so a
///   directory that only carries a `.git` line is no worktree;
/// - the tree does not hold a root: the plain directories in a root that is
///   itself a worktree share its key.
///
/// The primary checkout may hold a root, or be the workspace folder itself. Its
/// trust is then written as it is where the trees lie in the workspace, because
/// without it the spawn stops at the CLI's dialog.
///
/// The roots come first: outside them this opens no git file.
///
/// `dir` is judged where it resolves, as the trust key is; one that is relative
/// or does not resolve has no key.
pub fn allocated_worktree(dir: &Path, roots: &[(String, PathBuf)]) -> Result<(), String> {
    if !dir.is_absolute() {
        return Err(format!("{} is not an absolute path", dir.display()));
    }
    let resolved = std::fs::canonicalize(dir)
        .map_err(|e| format!("could not resolve {}: {e}", dir.display()))?;
    let tree = workspace_trust::git_root(&resolved)
        .ok_or_else(|| format!("{} is in no git repository", resolved.display()))?;
    if !roots.iter().any(|(_, root)| path_is_within(&tree, root)) {
        return Err(format!(
            "{} lies beneath no agent-worktree root",
            tree.display()
        ));
    }
    if let Some((label, _)) = roots.iter().find(|(_, root)| {
        std::fs::canonicalize(root).is_ok_and(|root| resolved_within(&root, &tree))
    }) {
        return Err(format!(
            "{} holds the agent-worktree root {label}",
            tree.display()
        ));
    }
    let dot_git = tree.join(".git");
    if !std::fs::symlink_metadata(&dot_git).is_ok_and(|m| m.is_file()) {
        return Err(format!(
            "{} is not a linked worktree's own .git file",
            dot_git.display()
        ));
    }
    verified_primary_checkout(&tree).map(|_| ())
}

/// Extract the PRIMARY checkout from a linked worktree's `.git` file.
///
/// The file's one line is `gitdir: <primary>/.git/worktrees/<name>`. The primary
/// checkout is everything before `/.git/worktrees/`. Pure over a string so the
/// separator handling (git writes forward slashes even on Windows; a
/// hand-edited file may not) is directly testable.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub fn primary_checkout_from_gitdir(raw: &str) -> Option<PathBuf> {
    let line = raw
        .lines()
        .find_map(|l| l.trim().strip_prefix("gitdir:"))?
        .trim();
    if line.is_empty() {
        return None;
    }
    let norm = line.replace('\\', "/");
    // Case-insensitive on the marker: the path segments are git's own, so
    // `.git/worktrees` is stable, but the drive-letter case is not and a
    // lowercase compare of the whole string would corrupt the returned path.
    let marker = "/.git/worktrees/";
    let idx = norm.find(marker)?;
    let primary = &norm[..idx];
    if primary.is_empty() {
        return None;
    }
    Some(PathBuf::from(primary))
}

/// The agent-worktree roots of this machine's workspace, labelled.
///
/// TWO roots, both live on this fleet (measured 2026-09-06 on the operator box:
/// `D:/qontinui-root/agent-worktrees` and `D:/qontinui-root/qontinui-worktrees`
/// both exist and both hold trees). The runner's own resolver
/// ([`crate::agent_worktree::canonical_paths::agent_worktree_root`]) names the
/// second and honours `QONTINUI_WORKTREE_ROOT` / `COORD_WORKTREE_ROOT`; the
/// first is coord's allocation naming, and omitting it would report every tree
/// under it as "not an allocated worktree".
///
/// The trees of a repository checked out outside the workspace lie beside that
/// checkout, and no root named here holds them.
///
/// A file-system root (`/`, `D:/`) named by a variable is left out: everything
/// on that machine or drive lies beneath it, so it tells no allocation from any
/// other worktree. Another mount point is not recognised as one, because a
/// volume may well be there for the worktrees alone.
pub fn agent_worktree_roots() -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Some(workspace_root) = crate::workspace_paths::runner_workspace_root().into_root() else {
        return out;
    };
    let resolved = crate::agent_worktree::canonical_paths::agent_worktree_root(
        &workspace_root.join(crate::agent_worktree::canonical_paths::WORKTREE_ROOT_DIRNAME),
    );
    out.push(("runner-resolved".to_string(), resolved.clone()));
    let coord_named = workspace_root.join("agent-worktrees");
    if coord_named != resolved {
        out.push(("coord-allocated".to_string(), coord_named));
    }
    out.retain(|(label, root)| {
        let whole = is_filesystem_root(root);
        if whole {
            warn!(
                root = %root.display(),
                label = %label,
                "trust gate: the agent-worktree root is a whole file system and is ignored — \
                 name a directory in it instead"
            );
        }
        !whole
    });
    out
}

/// Is `path`, or the place it leads to, the root of a file system?
fn is_filesystem_root(path: &Path) -> bool {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .parent()
        .is_none()
}

/// Is `child` the directory `root`, or beneath it?
///
/// The root and the tree need not be spelled alike: [`agent_worktree_roots`]
/// joins its roots onto the workspace root, while a tree arrives as the spawn
/// spelled it or resolved ([`judged_tree`]). So one directory reaches this test
/// under several spellings, and where both sides resolve through
/// `std::fs::canonicalize` (the identity the trust keys are built from,
/// [`workspace_trust::project_key`]) the DIRECTORIES decide, through the two
/// resolved paths ([`resolved_within`], [`same_resolved`]). Either of two
/// readings admits the child:
///
/// 1. **Resolved beneath the root.** This settles the spellings that differ
///    for one directory: a root that is itself a symlink, a Windows 8.3 short
///    name (`%TEMP%` is `C:\Users\RUNNER~1\…` on GitHub's Windows runners,
///    while `canonicalize` reports the long name), and the verbatim prefix
///    `canonicalize` adds on Windows (`\\?\C:\…`).
/// 2. **Resolved beneath one of the root's own entries.** The child's
///    resolved path lies beneath the resolved target of an entry
///    `<root>/<name>` whose target is itself named `<name>`. This is how the
///    fleet places a script allocation: `<root>/<id>` is a symlink onto a data
///    volume (`<data>/<id>`), so the tree's directory lies outside the root
///    whether it is spelled through the root or from the volume, as
///    `canonicalize` and git name it.
///
/// No other link inside a root carries the root with it. A tree reached
/// through an entry whose target is named otherwise, or through a link deeper
/// in an allocation, is judged by where it resolves. The bound matters because
/// conjunct 1 is more than a label: at the Report posture it is what lets the
/// primary-checkout mint fire ([`mints_primary_checkout_trust`] requires it
/// satisfied and conjunct 2 unmet), so admitting a link here would make the
/// primary checkout of whatever tree the link reaches a mint target.
///
/// When either side does not resolve, such as a root not yet materialized,
/// both are compared as given ([`unresolved_within`]).
fn path_is_within(child: &Path, root: &Path) -> bool {
    let (Ok(resolved_child), Ok(resolved_root)) =
        (std::fs::canonicalize(child), std::fs::canonicalize(root))
    else {
        return unresolved_within(child, root);
    };
    resolved_within(&resolved_child, &resolved_root)
        || resolved_child.ancestors().any(|dir| {
            dir.file_name().is_some_and(|name| {
                std::fs::canonicalize(resolved_root.join(name))
                    .is_ok_and(|target| same_resolved(&target, dir))
            })
        })
}

/// Is the resolved `child` the resolved `root`, or beneath it?
///
/// Off Windows a name may hold a `\` (on Linux, any byte but `/` and NUL), so
/// the two paths are compared name by name (`Path::starts_with`). The
/// spelling [`lexically_within`] compares rewrites `\` as a separator, as the
/// trust keys do, and would read a directory named `<root>\x` BESIDE the root
/// as `<root>/x` beneath it. On Windows neither separator can appear in a
/// name, so the spelling compare (verbatim prefix stripped) loses no boundary
/// between names. It does fold case, over every name in the spelling. That
/// matches Windows' default, case-insensitive lookup. It departs from it
/// where lookup is case-sensitive: under a directory with per-directory case
/// sensitivity enabled, and on a case-sensitive file system reached from
/// Windows, such as a `\\wsl.localhost` share or a case-sensitive SMB share.
/// It also departs for pairs such as U+212A KELVIN SIGN and `k`, which Rust's
/// lowercase equates and NTFS does not. In any of these, a directory beside
/// the root, or beside one of the root's ancestors, whose name folds to that
/// directory's name is read as that directory, and a tree at the matching
/// place beneath it reads as beneath the root. Creating one takes write
/// access to the parent of the root or of that ancestor. The residual stays
/// in this reading and in [`unresolved_within`]: the second reading of
/// [`path_is_within`] compares exactly ([`same_resolved`]), so it adds none
/// on the side of an entry's target.
fn resolved_within(child: &Path, root: &Path) -> bool {
    if cfg!(windows) {
        lexically_within(child, root)
    } else {
        child.starts_with(root)
    }
}

/// Do two resolved paths name one directory? Compared exactly, as paths, on
/// every OS: no name is case folded. On Windows `Path` equality folds only
/// the drive letter, which `canonicalize` reports in one case anyway.
///
/// [`path_is_within`]'s second reading asks this of the resolved target of an
/// entry of the root and an ancestor of the resolved child. Both come from
/// `std::fs::canonicalize`, which on Windows reports a directory by its final
/// path, verbatim prefix included. On a local volume each name is spelled as
/// the file system stores it. On a network path the server and share are
/// spelled as the route it was opened through named them, so two routes to
/// one directory can spell it differently (a short host name and its full
/// one, say); the compare then refuses, which is the side conjunct 1 must
/// fail on. A fold here, as [`resolved_within`] folds on Windows, would read a
/// directory beside that target, or beside one of its ancestors, whose name
/// folds to that directory's name (in a case-sensitive place, or U+212A KELVIN
/// SIGN against `k`) as that directory, and a tree beneath it as under the
/// root. Creating one takes write access on the target's side, typically a
/// data volume.
fn same_resolved(a: &Path, b: &Path) -> bool {
    a == b
}

/// Is `child`, as given, `root` as given, or beneath it? [`path_is_within`]
/// asks this when either side does not resolve.
///
/// Off Windows the two are compared name by name (`Path::starts_with`), as
/// [`resolved_within`] compares, once the verbatim prefix is stripped from
/// each ([`strip_verbatim_prefix`]). So a `\` stays part of its name, and a
/// directory named `<root>\x` beside a root that does not resolve is not read
/// as beneath it. A child with a `..` segment is refused, as
/// [`lexically_within`] refuses it: `<root>/../x` begins with `<root>` name by
/// name while the directory it names lies outside it. On Windows the spelling
/// compare decides ([`lexically_within`]).
///
/// [`strip_verbatim_prefix`]: qontinui_runner_lib::instance_env::strip_verbatim_prefix
fn unresolved_within(child: &Path, root: &Path) -> bool {
    if cfg!(windows) {
        return lexically_within(child, root);
    }
    let child = qontinui_runner_lib::instance_env::strip_verbatim_prefix(child);
    let root = qontinui_runner_lib::instance_env::strip_verbatim_prefix(root);
    !root.as_os_str().is_empty()
        && !child
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        && child.starts_with(&root)
}

/// Is `child` SPELLED beneath `root`? Production asks this on Windows only:
/// [`resolved_within`] asks it of the two resolved paths, and
/// [`unresolved_within`] of the paths as given when either side does not
/// resolve.
///
/// Both sides go through [`workspace_trust::to_key_string`], the normalizer the
/// trust keys use, which strips the verbatim prefix (`\\?\`, `\\?\UNC\`)
/// BEFORE it rewrites separators. In the other order the prefix becomes `//?/`
/// and is never stripped, so a canonicalized child never matched a plain root.
/// Case folds on Windows only, and the compare needs a segment boundary, so
/// `<root>-old/x` is not under `<root>`. A spelling with a `..` segment on
/// either side is refused: `<root>/../x` is under `<root>` to a string compare
/// while the directory it names is not. A resolved path carries no `..`, so
/// the refusal decides only when a side did not resolve. Both sides are then
/// compared as given, so it may fall on either spelling, and it fails closed.
fn lexically_within(child: &Path, root: &Path) -> bool {
    let (Some(c), Some(r)) = (comparable(child), comparable(root)) else {
        return false;
    };
    !r.is_empty() && (c == r || c.starts_with(&format!("{r}/")))
}

/// `path` as [`lexically_within`] compares it, or `None` when it carries a
/// `..` segment.
fn comparable(path: &Path) -> Option<String> {
    let key = spelling_key(path);
    (!key.split('/').any(|segment| segment == "..")).then_some(key)
}

/// Do `a` and `b` spell one path, normalized as [`lexically_within`]
/// normalizes it?
fn same_spelling(a: &Path, b: &Path) -> bool {
    spelling_key(a) == spelling_key(b)
}

/// The normalized spelling [`lexically_within`] and [`same_spelling`] compare:
/// [`workspace_trust::to_key_string`], case folded on Windows, without a
/// trailing separator.
fn spelling_key(path: &Path) -> String {
    let key = workspace_trust::to_key_string(path);
    #[cfg(windows)]
    let key = key.to_lowercase();
    key.trim_end_matches('/').to_string()
}

// ---------------------------------------------------------------------------
// Conjunct 2 — is the parent repo ALREADY trusted?
// ---------------------------------------------------------------------------

/// Decide conjunct 2: the parent repo's own project key must ALREADY read
/// trusted in the account config the spawn will use.
///
/// `parent` is the primary checkout the worktree was cut from; `read` is the
/// trust probe ([`super::spawn_preconditions::trust_verdict_in`] in production),
/// injected so the whole matrix is testable against fixtures.
///
/// **This is the conjunct that makes the write a derivation.** Only trust a
/// human already granted to the enclosing repo is projected onto the worktree;
/// nothing new is created. An `Untrusted` parent therefore yields `Failed`, and
/// an unreadable one yields `Unknown` — never a pass.
pub fn decide_parent_conjunct(
    parent: Option<&Path>,
    read: impl FnOnce(&str) -> TrustVerdict,
) -> ConjunctVerdict {
    let Some(parent) = parent else {
        return ConjunctVerdict::Unknown {
            reason: "the target's parent repo could not be derived".to_string(),
        };
    };
    let Some(key) = workspace_trust::project_key(parent) else {
        return ConjunctVerdict::Unknown {
            reason: format!(
                "no project key derivable for the parent repo {} (relative or unresolved)",
                parent.display()
            ),
        };
    };
    match read(&key) {
        TrustVerdict::Trusted => ConjunctVerdict::Satisfied {
            decided_by: "parent_project_key",
            detail: format!("{key} already reads hasTrustDialogAccepted=true for this account"),
        },
        TrustVerdict::Untrusted { reason } => ConjunctVerdict::Failed {
            decided_by: "parent_project_key",
            detail: format!(
                "{key} is NOT trusted for this account ({reason}) — trust is inherited, never \
                 created"
            ),
        },
        TrustVerdict::Unknown { reason } => ConjunctVerdict::Unknown {
            reason: format!("the parent repo {key}'s trust state could not be read: {reason}"),
        },
    }
}

// ---------------------------------------------------------------------------
// Conjunct 3 — does the write target the config dir the spawn will use?
// ---------------------------------------------------------------------------

/// Decide conjunct 3 by comparing the config file the write would touch against
/// the one the child will actually read.
///
/// `None` on either side means "the ambient default", which is a value, not an
/// absence — both sides are resolved to a concrete file before the comparison so
/// `Some(~/.claude)` and `None` cannot silently disagree. The two are one file
/// when [`same_config_file`] says so.
pub fn decide_config_dir_conjunct(
    write_target: Option<&Path>,
    child_reads: Option<&Path>,
) -> ConjunctVerdict {
    match (write_target, child_reads) {
        (Some(a), Some(b)) => {
            if same_config_file(a, b) {
                ConjunctVerdict::Satisfied {
                    decided_by: "single_account_resolution",
                    detail: format!("the write and the child both use {}", a.display()),
                }
            } else {
                ConjunctVerdict::Failed {
                    decided_by: "single_account_resolution",
                    detail: format!(
                        "the write would touch {} while the child reads {}",
                        a.display(),
                        b.display()
                    ),
                }
            }
        }
        (a, b) => ConjunctVerdict::Unknown {
            reason: format!(
                "the account config file could not be resolved on both sides (write={:?}, \
                 child={:?})",
                a.map(|p| p.display().to_string()),
                b.map(|p| p.display().to_string())
            ),
        },
    }
}

/// Are `a` and `b` one config FILE, the one the grant writes and the one the
/// child reads?
///
/// Each file's DIRECTORY is resolved through `std::fs::canonicalize`, so two
/// spellings of one account dir (a symlinked home, an 8.3 name, a verbatim
/// prefix) name one file. The file NAME is not followed. A config file that is
/// itself a symlink is a different file from the one it links to, because the
/// grant renames a temp file over the target path
/// ([`workspace_trust::ensure_runner_minted_trust_in`]'s atomic write): the rename
/// replaces the link instead of writing through it, and a child reading the
/// link's target would never see the key. A directory that does not resolve,
/// such as an account dir not created yet, is compared as spelled.
fn same_config_file(a: &Path, b: &Path) -> bool {
    let located = |path: &Path| match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => std::fs::canonicalize(dir)
            .map(|dir| dir.join(name))
            .unwrap_or_else(|_| path.to_path_buf()),
        _ => path.to_path_buf(),
    };
    same_spelling(&located(a), &located(b))
}

// =============================================================================
// The decision
// =============================================================================

/// What the gate decided for one spawn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum TrustGateDecision {
    /// The target already reads trusted. Nothing is minted, so there is nothing
    /// to derive and nothing to gate.
    AlreadyTrusted,
    /// Every conjunct holds: the write is DERIVED from trust a human already
    /// granted to the parent repo.
    Grant { rule: &'static str },
    /// Do not write; spawn anyway. The spawn may face the dialog or lose the
    /// workspace's hooks and MCP servers — visible, and strictly weaker than
    /// minting ambient trust.
    Withhold {
        rule: &'static str,
        failed: Vec<String>,
    },
    /// Do not write and do not spawn.
    SpawnBlocked {
        rule: &'static str,
        failed: Vec<String>,
    },
}

impl TrustGateDecision {
    pub fn label(&self) -> &'static str {
        match self {
            TrustGateDecision::AlreadyTrusted => "already_trusted",
            TrustGateDecision::Grant { .. } => "grant",
            TrustGateDecision::Withhold { .. } => "withhold",
            TrustGateDecision::SpawnBlocked { .. } => "spawn_blocked",
        }
    }

    /// True when the caller may write the trust flag.
    pub fn writes_trust(&self) -> bool {
        matches!(self, TrustGateDecision::Grant { .. })
    }

    /// True when the caller may go ahead and spawn.
    pub fn allows_spawn(&self) -> bool {
        !matches!(self, TrustGateDecision::SpawnBlocked { .. })
    }

    pub fn rule(&self) -> &'static str {
        match self {
            TrustGateDecision::AlreadyTrusted => "already-trusted-nothing-minted",
            TrustGateDecision::Grant { rule }
            | TrustGateDecision::Withhold { rule, .. }
            | TrustGateDecision::SpawnBlocked { rule, .. } => rule,
        }
    }

    /// The typed refusal a caller turns into a `spawn_blocked` report. `None`
    /// when the spawn may proceed.
    ///
    /// Always begins with [`SPAWN_BLOCKED_REFUSAL_PREFIX`], so a caller that
    /// only holds the rendered string — every `Result<_, String>` seam between
    /// here and the lifecycle post — can still classify it with
    /// [`is_spawn_blocked_refusal`].
    pub fn refusal(&self) -> Option<String> {
        match self {
            TrustGateDecision::SpawnBlocked { rule, failed }
                if *rule == RULE_GRANT_DID_NOT_LAND_ON_INTERACTIVE_PTY =>
            {
                Some(format!(
                    "{SPAWN_BLOCKED_REFUSAL_PREFIX} ({rule}): the workspace-trust grant for this \
                     target did not land, so an interactive child would wait on Claude Code's \
                     trust dialog — {}",
                    failed.join("; ")
                ))
            }
            TrustGateDecision::SpawnBlocked { rule, failed } => Some(format!(
                "{SPAWN_BLOCKED_REFUSAL_PREFIX} ({rule}): workspace trust could not be DERIVED \
                 for this target and the tenant's autonomy dial forbids minting it — {}",
                failed.join("; ")
            )),
            _ => None,
        }
    }
}

/// The fixed head of every [`TrustGateDecision::refusal`] string.
///
/// Same device as [`crate::resource_guard::CRITICAL_REFUSAL_PREFIX`], for the
/// same reason: the PTY seam (`TerminalManager::create`) returns
/// `Result<_, String>`, so by the time a refusal reaches the caller that posts
/// the coord lifecycle status it is text. The prefix is what lets that caller
/// say `phase: blocked` rather than `exited` for a spawn that never started a
/// child.
pub const SPAWN_BLOCKED_REFUSAL_PREFIX: &str = "spawn_blocked";

/// Whether an error string is a trust-gate refusal rendered by
/// [`TrustGateDecision::refusal`].
pub fn is_spawn_blocked_refusal(message: &str) -> bool {
    message.starts_with(SPAWN_BLOCKED_REFUSAL_PREFIX)
}

/// The entry [`annotate_unread_dial`] appends to a block's `failed` list when
/// the decision rests on a tenant dial that could NOT be read. It is NOT a
/// conjunct: it is always the LAST entry, after the failing conjuncts.
pub const DIAL_UNREAD_REFUSAL_MARKER: &str = "dial=unresolved-read";

/// Mark a [`TrustGateDecision::SpawnBlocked`] that rests on an UNREAD dial, so
/// the refusal TEXT says so. A caller that holds only the rendered string can
/// then tell a failed coord read, which is worth retrying at once, from a
/// standing verdict, without peeking the dial again after the fact. A second
/// peek can see a different dial than the one that decided: the cache may
/// refresh or expire in between. Every other decision, and a block reached on
/// a dial that WAS read, is returned unchanged.
pub fn annotate_unread_dial(
    decision: TrustGateDecision,
    dial: &DialResolution,
) -> TrustGateDecision {
    match (decision, dial) {
        (
            TrustGateDecision::SpawnBlocked { rule, mut failed },
            DialResolution::Unresolved { error },
        ) => {
            failed.push(format!(
                "{DIAL_UNREAD_REFUSAL_MARKER} (the tenant's autonomy dial could not be read: {error})"
            ));
            TrustGateDecision::SpawnBlocked { rule, failed }
        }
        (other, _) => other,
    }
}

/// Whether a [`TrustGateDecision::refusal`] string rests on an unread dial
/// (see [`annotate_unread_dial`]).
pub fn refusal_rests_on_unread_dial(message: &str) -> bool {
    // `refusal` joins `failed` with "; " after an em dash, so the marker always
    // opens an entry: match it at that boundary, not anywhere in the text (a
    // conjunct detail may quote a path). Not by splitting, either: the dial
    // error embedded in the marker's own entry may itself contain "; ".
    is_spawn_blocked_refusal(message)
        && (message.contains(&format!("— {DIAL_UNREAD_REFUSAL_MARKER} ("))
            || message.contains(&format!("; {DIAL_UNREAD_REFUSAL_MARKER} (")))
}

/// The pure decision core: no HTTP, no clock, no globals.
///
/// The whole matrix, so the failure directions are readable in one place:
///
/// | trust verdict | conjuncts | posture | decision |
/// |---|---|---|---|
/// | `Trusted` | — | any | `AlreadyTrusted` (nothing minted) |
/// | not trusted | all three hold | any | `Grant` |
/// | not trusted | any fails/UNKNOWN | `Report` | `Grant`, derivation logged |
/// | not trusted | any fails/UNKNOWN | `Withhold` | `Withhold` |
/// | not trusted | any fails/UNKNOWN | `Block` | `SpawnBlocked` |
pub fn decide(
    trust: &TrustVerdict,
    conjuncts: &Conjuncts,
    posture: EnforcementPosture,
) -> TrustGateDecision {
    if matches!(trust, TrustVerdict::Trusted) {
        return TrustGateDecision::AlreadyTrusted;
    }
    if conjuncts.all_satisfied() {
        return TrustGateDecision::Grant {
            rule: "derived-from-parent-repo-trust",
        };
    }
    let failed: Vec<String> = conjuncts
        .failing()
        .into_iter()
        .map(|(c, v)| format!("{}={} ({})", c.as_str(), v.label(), v.detail()))
        .collect();
    match posture {
        EnforcementPosture::Report => TrustGateDecision::Grant {
            rule: "dial-permits-underived-mint",
        },
        EnforcementPosture::Withhold => TrustGateDecision::Withhold {
            rule: "dial-withholds-underived-mint",
            failed,
        },
        EnforcementPosture::Block => TrustGateDecision::SpawnBlocked {
            rule: "dial-blocks-underived-mint",
            failed,
        },
    }
}

/// What kind of child the spawn surface is about to start — the one property
/// of the SURFACE (not the target, not the dial) that changes what a withheld
/// mint means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnSurface {
    /// A `claude --print` child (the headless funnel, the inline session
    /// builders). On an untrusted workspace it does not stop: it silently
    /// drops the workspace's hooks and MCP servers and runs on. A withheld
    /// mint therefore degrades the spawn visibly, which is what
    /// [`EnforcementPosture::Withhold`] promises.
    NonInteractive,
    /// An interactive `claude` execed into a PTY (every backend terminal
    /// spawn). On an untrusted workspace it HANGS on the trust dialog — the
    /// exact defect the plan exists to remove — and nothing in the runner
    /// observes that as a failure. A withheld mint here is not attenuation; it
    /// is the stall.
    InteractivePty,
}

/// Rule name for the one decision [`promote_for_surface`] changes.
const RULE_WITHHOLD_ON_INTERACTIVE_PTY: &str = "dial-withholds-underived-mint-on-interactive-pty";

/// Map a decision onto the surface it will be acted on.
///
/// Pure. Exactly one arm changes: a [`TrustGateDecision::Withhold`] reaching an
/// [`SpawnSurface::InteractivePty`] becomes a [`TrustGateDecision::SpawnBlocked`]
/// under its own rule, carrying the same failing conjuncts. The reasoning is in
/// [`posture_for`]'s Withhold paragraph: that posture is safe because a
/// `--print` child degrades instead of hanging, and that premise is false for a
/// PTY child. Refusing is the honest attenuation on that surface — a refusal is
/// a typed `spawn_failed phase=blocked` that coord and the operator can see; a
/// hang is a live terminal row with nobody in it. Every other decision, on
/// either surface, is returned unchanged: an already-trusted target still mints
/// nothing, a full derivation still grants, and a block is still a block.
pub fn promote_for_surface(
    decision: TrustGateDecision,
    surface: SpawnSurface,
) -> TrustGateDecision {
    match (decision, surface) {
        (TrustGateDecision::Withhold { failed, .. }, SpawnSurface::InteractivePty) => {
            TrustGateDecision::SpawnBlocked {
                rule: RULE_WITHHOLD_ON_INTERACTIVE_PTY,
                failed,
            }
        }
        (other, _) => other,
    }
}

/// Rule name for the decision [`promote_unlanded_grant`] produces.
pub const RULE_GRANT_DID_NOT_LAND_ON_INTERACTIVE_PTY: &str =
    "grant-did-not-land-on-interactive-pty";

/// Refuse an interactive spawn whose trust GRANT did not land.
///
/// Pure. `landing` is the grant's write result: `None` when no grant was
/// attempted, `Some(Ok(()))` when the flag now reads trusted (`Trusted` or
/// `AlreadyTrusted`), `Some(Err(why))` when it does not (`Skipped`, `Failed`,
/// or no account config file / project key to write). Exactly one arm changes:
/// a [`TrustGateDecision::Grant`] whose write did not land, reaching an
/// [`SpawnSurface::InteractivePty`], becomes [`TrustGateDecision::SpawnBlocked`]
/// under its own rule. The reasoning is [`promote_for_surface`]'s: a PTY child
/// in an untrusted directory does not degrade, it waits on Claude Code's trust
/// dialog with nobody to answer it. Measured 2026-10-28 (plan
/// `2026-10-28-merge-shepherd-slot-is-won-by-any-runner-regardless-of-role-or-load`
/// D6): a Merge Shepherd tab sat on that dialog. Which path let it through is
/// still to be probed, but a grant whose write made no change was recorded
/// only as a `debug!` line and the spawn went ahead, which is the gap this
/// closes. A refusal is a typed `spawn_blocked` the operator can see; a
/// hang is a live terminal with nobody in it. This only ever tightens: it can
/// turn a spawn into a refusal, never a refusal into a spawn, and it writes
/// nothing.
pub fn promote_unlanded_grant(
    decision: TrustGateDecision,
    surface: SpawnSurface,
    landing: Option<&Result<(), String>>,
) -> TrustGateDecision {
    match (&decision, surface, landing) {
        (TrustGateDecision::Grant { .. }, SpawnSurface::InteractivePty, Some(Err(why))) => {
            TrustGateDecision::SpawnBlocked {
                rule: RULE_GRANT_DID_NOT_LAND_ON_INTERACTIVE_PTY,
                failed: vec![format!("the workspace-trust grant did not land ({why})")],
            }
        }
        _ => decision,
    }
}

/// Whether this spawn must ALSO mint trust on the target's primary checkout.
///
/// The CLI keeps two trust readings for a linked worktree. Plain trust (hooks,
/// `.mcp.json`) accepts an entry at the worktree root. **Explicit** trust, which
/// gates the project-scoped grants in `.claude/settings.json` (permission
/// `allow` rules, `additionalDirectories`), is keyed on the worktree's
/// *canonical* root: the CLI follows `.git` → `gitdir` → `commondir` back to
/// the primary checkout and reads `projects[<primary>]` only. Trust found at the
/// worktree key alone counts as "through a parent directory's grant", so the
/// CLI raises its backstop trust dialog ("This folder pre-approves N tool
/// permissions … No, continue without these permissions") on every interactive
/// spawn, and a `--print` child silently runs without the grants. Read out of
/// the CLI 2.1.285 bundle on 2026-09-30 (the explicit-trust check resolves its
/// key through the worktree's `.git` → `gitdir` → `commondir`, and the backstop
/// dialog's decline arm is `gated_grants_backstop_declined`). Observed the same
/// day in the runner log: spawns whose worktree key was written `true` under an
/// account that did not trust the primary still raised the dialog; spawns under
/// an account that did, did not.
///
/// So the worktree-key write alone cannot clear that dialog. It is cleared only
/// by the primary checkout's key, which is exactly conjunct 2's subject:
///
/// - conjunct 2 **satisfied** → the key the CLI reads is already `true`;
///   nothing to mint.
/// - conjunct 2 not satisfied → minting it creates trust, which only
///   [`EnforcementPosture::Report`] authorises (the same dial arm that already
///   mints the underived worktree key). `Withhold` and `Block` leave it, so a
///   stricter tenant still gets the dialog it asked for.
///
/// Conjuncts 1 and 3 must also hold. Conjunct 1 is often decided by its LOCAL
/// arm (a linked worktree under an agent-worktree root) because the
/// already-trusted and PTY paths do not read coord's ledger, so it scopes the
/// mint to that layout rather than proving a coord row. Conjunct 3 keeps the
/// write in the account the child will actually read.
///
/// **Accepted scope.** The primary's key is broader than the worktree's: it
/// covers every CLI session later opened in the primary checkout, it is the
/// explicit-trust key of EVERY linked worktree of that repo (including ones
/// outside the agent roots, where conjunct 1 would fail), and a spawn straight
/// into the primary reads it as already trusted at any dial. The
/// stamp stops it from counting as a derivation source (conjunct 2) only.
/// Two further guards live outside this pure
/// predicate, in [`finish`]: the primary is re-verified from both ends of git's
/// worktree link ([`verified_primary_checkout`]) before anything is written,
/// and the entry is stamped [`workspace_trust::RUNNER_MINTED_FLAG`] so a later
/// spawn under a stricter dial cannot read it back as a derivation source.
///
/// Pure over its inputs; a target that is not a linked worktree has no primary
/// checkout distinct from itself and never mints here.
pub fn mints_primary_checkout_trust(
    decision: &TrustGateDecision,
    conjuncts: &Conjuncts,
    posture: EnforcementPosture,
    is_linked_worktree: bool,
) -> bool {
    is_linked_worktree
        && posture == EnforcementPosture::Report
        && conjuncts.coord_worktree_row.is_satisfied()
        && conjuncts.config_dir_pinned.is_satisfied()
        && matches!(
            decision,
            TrustGateDecision::AlreadyTrusted | TrustGateDecision::Grant { .. }
        )
        && !conjuncts.parent_repo_trusted.is_satisfied()
}

/// Resolve and verify the PRIMARY checkout of the linked worktree enclosing
/// `cwd`, returning it with the `projects` key to write for it.
///
/// The primary is derived the way the CLI derives it — from the worktree's
/// admin dir (`.git` file → `gitdir` → `commondir`) — and NOT from the path
/// parsed off the `.git` line, which anything able to write the worktree can
/// edit (a `gitdir: /home/u/.git/worktrees/x` line would otherwise name `$HOME`).
/// The link is checked from both ends before anything is written:
///
/// - the admin dir sits directly under `<common>/worktrees`, where `<common>`
///   is the admin dir's own `commondir` and is named `.git`;
/// - the admin dir's `gitdir` back-pointer resolves to THIS worktree's `.git`;
/// - the primary (`<common>`'s parent) holds `.git` as a directory.
///
/// Relative `gitdir`/`commondir` lines (git >= 2.48 `worktree.useRelativePaths`)
/// resolve against the file that holds them. `Err` carries the reason, for the
/// audit line.
pub fn verified_primary_checkout(cwd: &Path) -> Result<(PathBuf, String), String> {
    let canon = |p: &Path| {
        std::fs::canonicalize(p).map_err(|e| format!("could not resolve {}: {e}", p.display()))
    };
    let read_line = |file: &Path, prefix: Option<&str>| -> Result<String, String> {
        let raw = workspace_trust::read_git_link(file)
            .map_err(|e| format!("could not read {}: {e}", file.display()))?;
        raw.lines()
            .find_map(|l| match prefix {
                Some(p) => l.trim().strip_prefix(p).map(str::trim),
                None => Some(l.trim()),
            })
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .ok_or_else(|| format!("{} carries no usable line", file.display()))
    };
    let cwd = canon(cwd)?;
    let worktree = workspace_trust::git_root(&cwd)
        .ok_or_else(|| format!("{} is in no git repository", cwd.display()))?;
    let dot_git = worktree.join(".git");
    if !dot_git.is_file() {
        return Err(format!(
            "{} is not a linked worktree's .git file",
            dot_git.display()
        ));
    }
    let admin = canon(&worktree.join(read_line(&dot_git, Some("gitdir:"))?))?;
    // The line may name any directory, so its place is settled before a file is
    // read in it. Resolving it touches that place already, as git does in this
    // tree.
    let git_dir = admin
        .parent()
        .filter(|dir| dir.ends_with(".git/worktrees"))
        .and_then(Path::parent)
        .ok_or_else(|| {
            format!(
                "{} is not a worktree admin dir of a primary checkout's .git",
                admin.display()
            )
        })?;
    // Either file may be a link to any other, so a line that leads nowhere is
    // not repeated.
    let follow = |name: &str| {
        let file = admin.join(name);
        std::fs::canonicalize(admin.join(read_line(&file, None)?))
            .map_err(|e| format!("could not resolve what {} names: {e}", file.display()))
    };
    let common = follow("commondir")?;
    if common != git_dir {
        return Err(format!(
            "{}/commondir names {}, not the .git it lies in",
            admin.display(),
            common.display()
        ));
    }
    let back = follow("gitdir")?;
    if back != canon(&dot_git)? {
        return Err(format!(
            "{}/gitdir points at {}, not at this worktree",
            admin.display(),
            back.display()
        ));
    }
    let primary = common
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| format!("{} has no parent", common.display()))?;
    if !primary.join(".git").is_dir() {
        return Err(format!("{}/.git is not a directory", primary.display()));
    }
    Ok((primary.clone(), workspace_trust::to_key_string(&primary)))
}

/// Everything the gate derived for one spawn, flat enough to log and to POST.
#[derive(Debug, Clone, Serialize)]
pub struct TrustGateReport {
    pub cwd: String,
    pub project_key: Option<String>,
    pub account_config_file: Option<String>,
    pub parent_repo: Option<String>,
    pub trust: TrustVerdict,
    pub conjuncts: Conjuncts,
    pub dial: DialResolution,
    pub posture: EnforcementPosture,
    /// The surface the decision was promoted for — see [`promote_for_surface`].
    pub surface: SpawnSurface,
    pub decision: TrustGateDecision,
    /// The [`TrustOutcome`] of the write, when one was made. `None` when the
    /// decision withheld it or the target was already trusted.
    pub write_outcome: Option<String>,
    /// The [`TrustOutcome`] of the primary-checkout write, when
    /// [`mints_primary_checkout_trust`] called for one.
    pub primary_checkout_write_outcome: Option<String>,
}

// =============================================================================
// Production wiring
// =============================================================================

/// Resolve coord's path-keyed allocation ledger for `dir`.
///
/// Reuses [`crate::agent_worktree::custody::coord`]'s index verbatim rather than
/// adding a second reader of the same door — a divergent second join is how the
/// two would start disagreeing about what "allocated" means. The index is cached
/// for [`DIAL_TTL`] because it is one fleet-wide response (~1.5k rows on this
/// fleet) and a per-spawn fetch would be absurd — a PARTIAL index only for
/// [`PARTIAL_INDEX_TTL`], and never in place of a complete one younger than
/// [`COMPLETE_INDEX_PREFERRED_AGE`] (see [`choose_index`]).
///
/// **Only the PATH-keyed arm counts.** `owner_for` also answers from a
/// `(repo, branch)` binding, which names some OTHER worktree's allocation; that
/// arm leaves `allocation_session_id` unset, and `branch: None` disables it
/// outright. Reading it as a row for THIS path would be exactly the "trust the
/// path we are about to use" relaxation the plan forbids.
pub async fn coord_row_lookup(dir: &Path) -> CoordRowLookup {
    if crate::auth::device_bearer().is_none() {
        return CoordRowLookup::Unavailable {
            reason: "runner holds no device JWT".to_string(),
        };
    }
    match worktree_index().await {
        Ok(index) => row_for_dir(&index, dir),
        Err(e) => CoordRowLookup::Unavailable { reason: e },
    }
}

/// Answer one spawn directory from an ownership index.
fn row_for_dir(
    index: &crate::agent_worktree::custody::coord::CoordOwnership,
    dir: &Path,
) -> CoordRowLookup {
    // The ledger records a worktree's ROOT, so look the root up — a spawn into
    // `<worktree>/src-tauri` would otherwise miss its own allocation row, and
    // `norm_path_matches` only tolerates the ledger path being a SUFFIX of the
    // census path, never the census path being deeper.
    let tree = judged_tree(dir);
    // A row gives a path relative to the workspace, and a tree anywhere may end
    // in the same names. So a row speaks only of a tree beneath a root.
    let roots = agent_worktree_roots();
    if !roots.iter().any(|(_, root)| path_is_within(&tree, root)) {
        return no_row(index);
    }
    let ask = |tree: &Path| {
        let path = tree.to_string_lossy().replace('\\', "/");
        let repo =
            crate::agent_worktree::canonical_paths::repo_slug_for_path(tree).unwrap_or_default();
        lookup_in_index(index, &path, &repo)
    };
    match ask(&tree) {
        found @ CoordRowLookup::Matched { .. } => found,
        // One directory, two spellings: the row may match the resolved one.
        _ => ask(&std::fs::canonicalize(&tree).unwrap_or(tree)),
    }
}

/// Answer one path from an ownership index. Pure.
fn lookup_in_index(
    index: &crate::agent_worktree::custody::coord::CoordOwnership,
    path: &str,
    repo: &str,
) -> CoordRowLookup {
    match index
        .owner_for(path, repo, None)
        .and_then(|o| o.allocation_session_id)
    {
        Some(session_id) => CoordRowLookup::Matched { session_id },
        None => no_row(index),
    }
}

/// The answer where an ownership index holds no row. Pure.
///
/// **A miss in a PARTIAL index is `Unavailable`, never `NoRow`.** The index is
/// built by walking `GET /coord/sessions/worktrees`'s cursor; when that walk
/// stopped before coord's last page (`CoordOwnership::partial`), the row may
/// simply sit on a page that was not read, so "no row" would be a confident
/// wrong answer — the same reason rung 4 of [`decide_worktree_conjunct`] exists.
fn no_row(index: &crate::agent_worktree::custody::coord::CoordOwnership) -> CoordRowLookup {
    match &index.partial {
        Some(p) => CoordRowLookup::Unavailable {
            reason: format!("no row in a PARTIAL allocation index: {p}"),
        },
        None => CoordRowLookup::NoRow,
    }
}

type OwnershipIndex = std::sync::Arc<crate::agent_worktree::custody::coord::CoordOwnership>;

/// Whether a cached index of this completeness and age may answer without a
/// refetch. Pure. A complete index lives [`DIAL_TTL`]; a partial one only
/// [`PARTIAL_INDEX_TTL`].
fn cached_index_is_fresh(partial: bool, age: Duration) -> bool {
    age <= if partial { PARTIAL_INDEX_TTL } else { DIAL_TTL }
}

/// What to do with a freshly fetched index, given what is cached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexChoice {
    /// Store the fetched index and answer from it.
    TakeFetched,
    /// Leave the cached (complete) index in place and answer from it; the
    /// fetched one was partial.
    KeepCached,
}

/// Decide between a cached index (`(partial, age)`, if any) and a freshly
/// fetched one. Pure.
///
/// **A fresh PARTIAL index never replaces a COMPLETE one still within
/// [`COMPLETE_INDEX_PREFERRED_AGE`]** — see that constant for why the stale
/// complete answer is the better one. Every other case takes the fetch: a
/// complete fetch always wins, and a partial fetch beats a cached partial (it
/// is newer) or a complete one past its preferred age.
fn choose_index(cached: Option<(bool, Duration)>, fetched_partial: bool) -> IndexChoice {
    match cached {
        Some((false, age)) if fetched_partial && age <= COMPLETE_INDEX_PREFERRED_AGE => {
            IndexChoice::KeepCached
        }
        _ => IndexChoice::TakeFetched,
    }
}

struct IndexCache {
    index: Option<OwnershipIndex>,
    fetched_at: Option<Instant>,
    last_attempt: Option<Instant>,
    last_error: Option<String>,
}

static WORKTREE_INDEX: Lazy<tokio::sync::Mutex<IndexCache>> = Lazy::new(|| {
    tokio::sync::Mutex::new(IndexCache {
        index: None,
        fetched_at: None,
        last_attempt: None,
        last_error: None,
    })
});

async fn worktree_index() -> Result<OwnershipIndex, String> {
    let mut guard = WORKTREE_INDEX.lock().await;
    if let (Some(idx), Some(at)) = (&guard.index, guard.fetched_at) {
        if cached_index_is_fresh(idx.partial.is_some(), at.elapsed()) {
            return Ok(idx.clone());
        }
    }
    let backing_off = guard
        .last_attempt
        .map(|at| at.elapsed() <= DIAL_ERROR_BACKOFF)
        .unwrap_or(false);
    if !backing_off {
        guard.last_attempt = Some(Instant::now());
        // `fetch_ownership` walks a paged ledger; its budget bounds the WHOLE
        // walk. The survey's budget is far too long in front of a spawn, so the
        // spawn path passes `LEDGER_TIMEOUT`: a walk that runs out after page
        // one returns a PARTIAL index (a miss in it reads `Unavailable`, see
        // `lookup_in_index`), and one that gets no page at all errors into
        // `Unavailable`, which conjunct 1 already answers from local evidence.
        // The outer timeout is only a backstop past the walk's own deadline.
        let fetched = tokio::time::timeout(
            LEDGER_TIMEOUT + Duration::from_secs(1),
            crate::agent_worktree::custody::coord::fetch_ownership(LEDGER_TIMEOUT),
        )
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "the allocation ledger did not answer within {}s",
                LEDGER_TIMEOUT.as_secs()
            ))
        });
        match fetched {
            Ok(Some(idx)) => {
                let cached = match (&guard.index, guard.fetched_at) {
                    (Some(c), Some(at)) => Some((c.partial.is_some(), at.elapsed())),
                    _ => None,
                };
                match choose_index(cached, idx.partial.is_some()) {
                    IndexChoice::TakeFetched => {
                        let idx = std::sync::Arc::new(idx);
                        guard.index = Some(idx.clone());
                        guard.fetched_at = Some(Instant::now());
                        guard.last_error = None;
                        return Ok(idx);
                    }
                    IndexChoice::KeepCached => {
                        // `fetched_at` is NOT bumped: the complete index keeps
                        // aging toward `COMPLETE_INDEX_PREFERRED_AGE`, and
                        // `last_attempt` (set above) spaces the next walk by
                        // `DIAL_ERROR_BACKOFF`.
                        if let Some(p) = &idx.partial {
                            debug!(
                                "trust gate: kept the complete allocation index over a fresh \
                                 PARTIAL one ({p})"
                            );
                        }
                        if let Some(c) = &guard.index {
                            return Ok(c.clone());
                        }
                    }
                }
            }
            Ok(None) => {
                guard.last_error = Some("no coord base configured".to_string());
            }
            Err(e) => {
                guard.last_error = Some(e);
            }
        }
    }
    // A last-known-good index still answers, capped exactly like the dial.
    if let (Some(idx), Some(at)) = (&guard.index, guard.fetched_at) {
        if at.elapsed() <= MAX_DIAL_AGE {
            return Ok(idx.clone());
        }
    }
    Err(guard
        .last_error
        .clone()
        .unwrap_or_else(|| "the allocation ledger has never been read on this runner".to_string()))
}

/// Build the three conjuncts for one spawn target.
///
/// Pure over its injected inputs, which is what makes each conjunct testable
/// failing ALONE.
pub fn derive_conjuncts(
    cwd: &Path,
    coord: &CoordRowLookup,
    roots: &[(String, PathBuf)],
    write_target: Option<&Path>,
    child_reads: Option<&Path>,
    read_parent_trust: impl FnOnce(&str) -> TrustVerdict,
) -> (Conjuncts, Option<PathBuf>) {
    let local = local_worktree_shape(cwd, roots);
    let parent = match &local {
        LocalWorktreeShape::UnderAgentWorktreeRoot { parent, .. }
        | LocalWorktreeShape::LinkedWorktreeElsewhere { parent } => Some(parent.clone()),
        LocalWorktreeShape::NotALinkedWorktree | LocalWorktreeShape::Undetermined { .. } => None,
    };
    let conjuncts = Conjuncts {
        coord_worktree_row: decide_worktree_conjunct(coord, &local),
        parent_repo_trusted: decide_parent_conjunct(parent.as_deref(), read_parent_trust),
        config_dir_pinned: decide_config_dir_conjunct(write_target, child_reads),
    };
    (conjuncts, parent)
}

/// Resolve the account config FILE for a `CLAUDE_CONFIG_DIR`, with `None`
/// meaning the ambient default. Mirrors
/// [`super::spawn_preconditions`]'s own resolution so the two cannot drift.
fn config_file_for(config_dir: Option<&str>) -> Option<PathBuf> {
    match config_dir {
        Some(dir) => Some(Path::new(dir).join(workspace_trust::CONFIG_FILE)),
        None => dirs::home_dir().map(|h| h.join(workspace_trust::CONFIG_FILE)),
    }
}

/// **The spawn-path entry point.** Derive trust for `cwd`, act on the verdict,
/// and return what was decided.
///
/// `trust` is the verdict Phase 1 already computed for this spawn — passed in
/// rather than re-probed, because a second probe would key a different question
/// and read as authoritative.
///
/// `config_dir` is the `CLAUDE_CONFIG_DIR` the spawn RESOLVED; `child_config_dir`
/// is what the child will actually be pinned to. At the headless funnel they
/// are equal by construction, and conjunct 3 checks that rather than assuming
/// it.
///
/// This door is the `--print` funnel's, so the decision is taken for
/// [`SpawnSurface::NonInteractive`]; the PTY surfaces go through
/// [`pre_accept_for_account_sync`] and say so.
pub async fn pre_accept_for_spawn(
    cwd: &str,
    trust: &TrustVerdict,
    config_dir: Option<&str>,
    child_config_dir: Option<&str>,
) -> TrustGateReport {
    // No worktree key will be minted for an already-trusted target, so skip the
    // coord LEDGER read that would justify one — this is the common path once a
    // repo has been spawned into, and it must not put a fleet-wide fetch in
    // front of every spawn. The dial IS resolved (TTL-cached), because this path
    // may still mint the primary checkout's key and that write is dial-gated.
    if matches!(trust, TrustVerdict::Trusted) {
        return finish(
            cwd,
            trust,
            config_dir,
            child_config_dir,
            CoordRowLookup::Unavailable {
                reason: "already trusted; ledger not consulted".to_string(),
            },
            resolve_dial().await,
            SpawnSurface::NonInteractive,
        );
    }
    let dial = resolve_dial().await;
    let coord = coord_row_lookup(Path::new(cwd)).await;
    finish(
        cwd,
        trust,
        config_dir,
        child_config_dir,
        coord,
        dial,
        SpawnSurface::NonInteractive,
    )
}

/// The synchronous core, for spawn surfaces that cannot await.
///
/// Identical to [`pre_accept_for_spawn`] except that coord's ledger is only
/// PEEKED (never fetched), so conjunct 1 falls to its locally observable arm.
/// That is the honest shape: this path must not make a network call, and a
/// conjunct it could not ask coord about says so rather than pretending.
///
/// `config_dir` is the account the WRITE targets; `child_config_dir` is what
/// the child will actually read. Private: every blocking surface enters through
/// [`pre_accept_for_account_sync`], which also computes the verdict.
fn pre_accept_for_spawn_sync(
    cwd: &str,
    trust: &TrustVerdict,
    config_dir: Option<&str>,
    child_config_dir: Option<&str>,
    surface: SpawnSurface,
) -> TrustGateReport {
    let dial = peek_dial();
    let coord = CoordRowLookup::Unavailable {
        reason: "no async context on this spawn path; coord ledger not consulted".to_string(),
    };
    finish(
        cwd,
        trust,
        config_dir,
        child_config_dir,
        coord,
        dial,
        surface,
    )
}

/// **The blocking-surface entry point**, for a spawn whose account is ALREADY
/// RESOLVED to one `CLAUDE_CONFIG_DIR` (`None` = the ambient default) — the
/// inline session builders, the PTY seam when the caller states the account,
/// and an account migration deciding for its destination.
///
/// Computes the Phase-1 trust verdict for that exact `(cwd, config dir)` pair
/// and gates it with the same dir on both sides of conjunct 3. One helper rather
/// than three copies of the pair, so a fourth blocking surface cannot compute
/// the verdict against one account and gate another. `surface` says what kind
/// of child follows, which is what decides whether a withheld mint is a
/// degradation or a hang ([`promote_for_surface`]).
pub fn pre_accept_for_account_sync(
    cwd: &str,
    config_dir: Option<&str>,
    surface: SpawnSurface,
) -> TrustGateReport {
    let trust = super::spawn_preconditions::trust_precondition(cwd, config_dir);
    pre_accept_for_spawn_sync(cwd, &trust.verdict, config_dir, config_dir, surface)
}

/// Conjunct 2's reading of the parent repo `key`, shared by [`finish`] and
/// [`finish_add_dir_sibling`] so the two cannot disagree about what counts as
/// a human grant.
///
/// `verified_primary` is the primary checkout verified from both ends of git's
/// worktree link ([`verified_primary_checkout`]); the `key` conjunct 2 is asked
/// about was parsed off the worktree's editable `.git` line, so it only counts
/// when it IS that verified primary.
fn parent_trust_reading(
    write_target: Option<&Path>,
    verified_primary: &Result<(PathBuf, String), String>,
    key: &str,
) -> TrustVerdict {
    match (write_target, verified_primary) {
        (_, Err(reason)) => TrustVerdict::Unknown {
            reason: format!("the primary checkout could not be verified: {reason}"),
        },
        (_, Ok((_, verified))) if verified.as_str() != key => TrustVerdict::Unknown {
            reason: format!(
                "the `.git` line names {key}, but the worktree's admin dir belongs to {verified}"
            ),
        },
        // Trust the runner stamped as its own mint is never a derivation
        // source: counting it would let a mint made under a permissive dial
        // satisfy conjunct 2 — and so bypass Withhold/Block — under a stricter
        // one. Unstamped writes from builds predating the stamp still count.
        (Some(file), _) if workspace_trust::is_runner_minted(file, key) => {
            TrustVerdict::Untrusted {
                reason: "runner-minted trust (qontinuiRunnerMintedTrust) is not a human grant",
            }
        }
        (Some(file), _) => super::spawn_preconditions::trust_verdict_in(file, key),
        (None, _) => TrustVerdict::Unknown {
            reason: "no account config file resolved".to_string(),
        },
    }
}

fn finish(
    cwd: &str,
    trust: &TrustVerdict,
    config_dir: Option<&str>,
    child_config_dir: Option<&str>,
    coord: CoordRowLookup,
    dial: DialResolution,
    surface: SpawnSurface,
) -> TrustGateReport {
    let (posture, posture_rule) = posture_for(&dial);
    let write_target = config_file_for(config_dir);
    let child_reads = config_file_for(child_config_dir);
    let roots = agent_worktree_roots();
    let project_key = workspace_trust::project_key(Path::new(cwd));
    // The primary checkout verified from both ends of git's worktree link. The
    // `parent` that conjunct 2 is asked about was parsed off the worktree's
    // editable `.git` line, so it only counts when it IS this verified primary.
    let verified_primary = verified_primary_checkout(Path::new(cwd));

    let read_parent =
        |key: &str| parent_trust_reading(write_target.as_deref(), &verified_primary, key);
    let (conjuncts, parent) = derive_conjuncts(
        Path::new(cwd),
        &coord,
        &roots,
        write_target.as_deref(),
        child_reads.as_deref(),
        read_parent,
    );
    let decision = annotate_unread_dial(
        promote_for_surface(decide(trust, &conjuncts, posture), surface),
        &dial,
    );

    let mut write_outcome = None;
    // Whether a GRANT actually left the flag trusted — read by
    // `promote_unlanded_grant` below. `None`: no grant was attempted.
    let mut grant_landing: Option<Result<(), String>> = None;
    if decision.writes_trust() {
        grant_landing = Some(Err(
            "no account config file or project key resolved, so nothing was written".to_string(),
        ));
        if let (Some(file), Some(key)) = (&write_target, &project_key) {
            // A derived grant projects a human's trust; an underived one is the
            // runner's own and is stamped so it can never be derived FROM.
            let outcome = if conjuncts.all_satisfied() {
                workspace_trust::ensure_trusted_in(file, key)
            } else {
                workspace_trust::ensure_runner_minted_trust_in(file, key)
            };
            // The one line that answers "why is this directory trusted?".
            // `info!`, not `debug!`: this is the record that a live,
            // credential-bearing account file was rewritten to grant a
            // security control, and it must be visible at the default level.
            match &outcome {
                TrustOutcome::Trusted => info!(
                    project_key = %key,
                    config_file = %file.display(),
                    parent_repo = parent.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "<none>".into()),
                    rule = decision.rule(),
                    dial = ?dial,
                    posture = ?posture,
                    posture_rule,
                    derivation = %conjuncts.derivation(),
                    "trust gate: GRANTED workspace trust — derivation recorded"
                ),
                other => debug!(
                    project_key = %key,
                    config_file = %file.display(),
                    outcome = ?other,
                    "trust gate: grant made no change"
                ),
            }
            grant_landing = Some(match &outcome {
                TrustOutcome::Trusted | TrustOutcome::AlreadyTrusted => Ok(()),
                other => Err(format!("{other:?}")),
            });
            write_outcome = Some(format!("{outcome:?}"));
        }
    }
    let decision = promote_unlanded_grant(decision, surface, grant_landing.as_ref());

    let mut primary_checkout_write_outcome = None;
    if mints_primary_checkout_trust(&decision, &conjuncts, posture, parent.is_some()) {
        let verified = match (&write_target, &verified_primary) {
            (Some(file), Ok((_, key))) => Ok((file, key.clone())),
            (Some(_), Err(reason)) => Err(reason.clone()),
            (None, _) => Err("no account config file resolved".to_string()),
        };
        match verified {
            Ok((file, key)) => {
                let outcome = workspace_trust::ensure_runner_minted_trust_in(file, &key);
                match &outcome {
                    TrustOutcome::Trusted => info!(
                        primary_key = %key,
                        worktree = %cwd,
                        config_file = %file.display(),
                        rule = "dial-permits-underived-primary-checkout-mint",
                        dial = ?dial,
                        posture = ?posture,
                        posture_rule,
                        derivation = %conjuncts.derivation(),
                        "trust gate: GRANTED primary-checkout trust (underived, stamped \
                         runner-minted) — the CLI keys a linked worktree's explicit trust, which \
                         gates its project permission grants, on the primary checkout"
                    ),
                    TrustOutcome::Failed(e) => warn!(
                        primary_key = %key,
                        config_file = %file.display(),
                        error = %e,
                        "trust gate: primary-checkout trust write FAILED — the spawn may raise \
                         the CLI's backstop trust dialog"
                    ),
                    other => debug!(
                        primary_key = %key,
                        config_file = %file.display(),
                        outcome = ?other,
                        "trust gate: primary-checkout grant made no change"
                    ),
                }
                primary_checkout_write_outcome = Some(format!("{outcome:?}"));
            }
            Err(reason) => {
                warn!(
                    worktree = %cwd,
                    parent_repo = parent.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "<none>".into()),
                    reason = %reason,
                    "trust gate: primary-checkout trust NOT minted — the primary could not be \
                     verified; the spawn may raise the CLI's backstop trust dialog"
                );
                primary_checkout_write_outcome = Some(format!("Unverified({reason})"));
            }
        }
    }

    match &decision {
        TrustGateDecision::AlreadyTrusted => debug!(
            cwd = %cwd,
            project_key = project_key.as_deref().unwrap_or("<underivable>"),
            primary_checkout = primary_checkout_write_outcome.as_deref().unwrap_or("<not called for>"),
            "trust gate: target already trusted — no worktree key minted, nothing gated"
        ),
        TrustGateDecision::Grant { .. } => {}
        TrustGateDecision::Withhold { rule, failed } => warn!(
            cwd = %cwd,
            project_key = project_key.as_deref().unwrap_or("<underivable>"),
            rule,
            dial = ?dial,
            posture_rule,
            failed = %failed.join("; "),
            derivation = %conjuncts.derivation(),
            "trust gate: WITHHELD the trust write — the spawn proceeds and may face the \
             workspace-trust dialog or silently lose this workspace's hooks and MCP servers"
        ),
        TrustGateDecision::SpawnBlocked { rule, failed }
            if *rule == RULE_GRANT_DID_NOT_LAND_ON_INTERACTIVE_PTY =>
        {
            warn!(
                cwd = %cwd,
                project_key = project_key.as_deref().unwrap_or("<underivable>"),
                rule,
                dial = ?dial,
                surface = ?surface,
                failed = %failed.join("; "),
                write_outcome = write_outcome.as_deref().unwrap_or("<no write>"),
                "trust gate: SPAWN BLOCKED — the trust grant did not land, and an interactive \
                 child in an untrusted directory waits on the trust dialog with nobody to answer it"
            )
        }
        TrustGateDecision::SpawnBlocked { rule, failed } => warn!(
            cwd = %cwd,
            project_key = project_key.as_deref().unwrap_or("<underivable>"),
            rule,
            dial = ?dial,
            posture_rule,
            surface = ?surface,
            failed = %failed.join("; "),
            derivation = %conjuncts.derivation(),
            "trust gate: SPAWN BLOCKED — workspace trust could not be derived and the tenant's \
             autonomy dial forbids minting it"
        ),
    }

    TrustGateReport {
        cwd: cwd.to_string(),
        project_key,
        account_config_file: write_target.map(|p| p.to_string_lossy().into_owned()),
        parent_repo: parent.map(|p| p.to_string_lossy().into_owned()),
        trust: trust.clone(),
        conjuncts,
        dial,
        posture,
        surface,
        decision,
        write_outcome,
        primary_checkout_write_outcome,
    }
}

// =============================================================================
// `--add-dir` siblings
// =============================================================================

/// What the gate derived for ONE `--add-dir` sibling of a spawn, flat enough to
/// log and to assert on.
#[derive(Debug, Clone, Serialize)]
pub struct SiblingTrustReport {
    /// The `--add-dir` directory as the launch named it.
    pub sibling: String,
    /// The `projects` key the CLI consults for this sibling — the PRIMARY
    /// checkout's for a linked worktree, the sibling's own git root otherwise.
    /// `None` when it could not be established (an unverifiable worktree link).
    pub consulted_key: Option<String>,
    pub account_config_file: Option<String>,
    pub conjuncts: Conjuncts,
    pub dial: DialResolution,
    pub posture: EnforcementPosture,
    pub surface: SpawnSurface,
    /// `AlreadyTrusted` (nothing written), `Grant` (the consulted key was
    /// written), or `Withhold` / `SpawnBlocked` (it was not, and the sibling
    /// will raise the CLI's add-dir dialog).
    pub decision: TrustGateDecision,
    pub write_outcome: Option<String>,
}

/// Rule: the sibling's `.git` is a file whose worktree link could not be
/// verified from both ends, so its primary checkout — the key the CLI consults —
/// is unknown, and no dial may mint trust for a key the runner cannot name.
const RULE_SIBLING_PRIMARY_UNVERIFIED: &str = "add-dir-sibling-primary-checkout-unverified";

/// Rule: the dial permits an underived mint, but the primary-checkout mint's own
/// guards ([`mints_primary_checkout_trust`]: coord-worktree and pinned-config
/// conjuncts) did not hold, so nothing the CLI consults was written.
const RULE_SIBLING_MINT_NOT_PERMITTED: &str = "add-dir-sibling-primary-checkout-mint-not-permitted";

/// Rule: the mint was permitted and attempted, and the account file still does
/// not carry the key (an IO failure, or a write the trust module skipped).
const RULE_SIBLING_WRITE_DID_NOT_LAND: &str = "add-dir-sibling-trust-write-did-not-land";

/// A sibling whose trust did not land: a refusal on a PTY (where the CLI's
/// add-dir dialog would hang the session with nobody to answer it), a
/// withholding degradation on a `--print` child.
fn sibling_trust_not_landed(
    rule: &'static str,
    failed: Vec<String>,
    surface: SpawnSurface,
) -> TrustGateDecision {
    match surface {
        SpawnSurface::InteractivePty => TrustGateDecision::SpawnBlocked { rule, failed },
        SpawnSurface::NonInteractive => TrustGateDecision::Withhold { rule, failed },
    }
}

/// **The `--add-dir` entry point.** Derive workspace trust for one `--add-dir`
/// sibling of a spawn whose account is RESOLVED to `config_dir` (`None` = the
/// ambient default), before the child execs.
///
/// Claude Code raises a per-session "Adding a new directory … Yes, add it"
/// dialog at startup for every `--add-dir` directory whose PRIMARY checkout
/// (`.git` → `gitdir` → `commondir`, the same derivation as explicit trust,
/// [`mints_primary_checkout_trust`]) the account has not trusted. Measured on
/// CLI 2.1.332 (plan
/// `2026-11-27-runner-spawned-continuations-park-on-claude-code-worktree-trust-prompt`
/// Phase 0): the dialog appears iff the pinned account lacks the first
/// untrusted sibling's primary key — so a key at the sibling worktree's own
/// path is not NEEDED to clear it (whether such a key alone would clear it was
/// not measured) — and an unattended PTY parks on it forever.
///
/// So the key gated here is the one the CLI consults, and only that key is
/// written — never the sibling worktree's own:
///
/// - the consulted key already reads trusted (a human grant or an earlier
///   runner mint — the CLI does not distinguish them) → `AlreadyTrusted`,
///   nothing written;
/// - the sibling is a linked worktree whose link does not verify (a forged or
///   foreign `gitdir`) → refused at EVERY dial: the runner cannot name the key
///   the CLI will consult, so it must not mint one;
/// - otherwise the same matrix the spawn cwd gets ([`decide`] →
///   [`promote_for_surface`] → [`annotate_unread_dial`]) at the tenant's dial,
///   and the write itself is the cwd arm's primary-checkout mint, under the
///   same guards ([`mints_primary_checkout_trust`]) and the same
///   runner-minted stamp. The guards apply to the consulted KEY however it was
///   reached: a sibling that is itself a primary checkout (named directly, not
///   through a linked worktree) is put through them too, so its key is minted
///   on no weaker terms than when a linked worktree leads to it — and since it
///   is not an allocated worktree, conjunct 1 does not hold for it and nothing
///   is minted;
/// - a grant that does not LAND (the mint's guards fail, or the write fails)
///   is a refusal on [`SpawnSurface::InteractivePty`], rendered by
///   [`TrustGateDecision::refusal`] so [`is_spawn_blocked_refusal`] classifies
///   it, exactly as the cwd arm refuses.
///
/// Synchronous for the PTY seam: the dial is PEEKED and coord's ledger is not
/// consulted, so conjunct 1 falls to its locally observable arm, as on
/// [`pre_accept_for_account_sync`].
pub fn pre_accept_add_dir_sibling_sync(
    sibling: &str,
    config_dir: Option<&str>,
    surface: SpawnSurface,
) -> SiblingTrustReport {
    finish_add_dir_sibling(sibling, config_dir, peek_dial(), surface)
}

fn finish_add_dir_sibling(
    sibling: &str,
    config_dir: Option<&str>,
    dial: DialResolution,
    surface: SpawnSurface,
) -> SiblingTrustReport {
    let (posture, posture_rule) = posture_for(&dial);
    let config_file = config_file_for(config_dir);
    let sibling_path = Path::new(sibling);
    let verified_primary = verified_primary_checkout(sibling_path);
    let coord = CoordRowLookup::Unavailable {
        reason: "no async context on this spawn path; coord ledger not consulted".to_string(),
    };
    let (conjuncts, parent) = derive_conjuncts(
        sibling_path,
        &coord,
        &agent_worktree_roots(),
        config_file.as_deref(),
        config_file.as_deref(),
        |key| parent_trust_reading(config_file.as_deref(), &verified_primary, key),
    );
    // A linked worktree is one whose git root holds `.git` as a FILE — read
    // directly rather than off `parent`, which is `None` for an unparseable
    // `.git` line and would let a malformed link pass as a primary checkout.
    let is_linked_worktree = judged_tree(sibling_path).join(".git").is_file();
    let report = |consulted_key: Option<String>,
                  decision: TrustGateDecision,
                  write_outcome: Option<String>,
                  conjuncts: Conjuncts| SiblingTrustReport {
        sibling: sibling.to_string(),
        consulted_key,
        account_config_file: config_file
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        conjuncts,
        dial: dial.clone(),
        posture,
        surface,
        decision,
        write_outcome,
    };

    let consulted_key = match (&verified_primary, is_linked_worktree) {
        (Ok((_, key)), _) => key.clone(),
        (Err(reason), true) => {
            let decision = sibling_trust_not_landed(
                RULE_SIBLING_PRIMARY_UNVERIFIED,
                vec![format!(
                    "add-dir sibling {sibling}: its primary checkout could not be verified \
                     ({reason}), so the key the CLI consults is unknown and nothing was minted"
                )],
                surface,
            );
            warn!(
                sibling = %sibling,
                parent_repo = parent.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "<none>".into()),
                reason = %reason,
                rule = RULE_SIBLING_PRIMARY_UNVERIFIED,
                surface = ?surface,
                decision = decision.label(),
                "trust gate: add-dir sibling REFUSED — its worktree link does not verify from both \
                 ends, so no trust is minted for it at any dial"
            );
            return report(None, decision, None, conjuncts);
        }
        // Not a linked worktree: the sibling is its own primary checkout (or no
        // repository at all), and the CLI consults its own key.
        (Err(_), false) => match workspace_trust::project_key(sibling_path) {
            Some(key) => key,
            None => {
                let decision = sibling_trust_not_landed(
                    RULE_SIBLING_PRIMARY_UNVERIFIED,
                    vec![format!(
                        "add-dir sibling {sibling}: no trust key could be derived for it (the \
                         path does not resolve)"
                    )],
                    surface,
                );
                warn!(
                    sibling = %sibling,
                    surface = ?surface,
                    decision = decision.label(),
                    "trust gate: add-dir sibling REFUSED — no trust key could be derived for it"
                );
                return report(None, decision, None, conjuncts);
            }
        },
    };

    let verdict = match &config_file {
        Some(file) => super::spawn_preconditions::trust_verdict_in(file, &consulted_key),
        None => TrustVerdict::Unknown {
            reason: "no account config file resolved".to_string(),
        },
    };
    let decision = annotate_unread_dial(
        promote_for_surface(decide(&verdict, &conjuncts, posture), surface),
        &dial,
    );
    if matches!(decision, TrustGateDecision::AlreadyTrusted) {
        debug!(
            sibling = %sibling,
            consulted_key = %consulted_key,
            "trust gate: add-dir sibling already trusted — nothing written"
        );
        return report(Some(consulted_key), decision, None, conjuncts);
    }

    // `true` for EITHER shape: the consulted key is a primary checkout's
    // whether a linked worktree led to it or the sibling names the checkout
    // directly, and the same key must not be minted on weaker terms because
    // of how the launch spelled it.
    let mut write_outcome = None;
    let decision = if !decision.writes_trust() {
        decision
    } else if !mints_primary_checkout_trust(&decision, &conjuncts, posture, true) {
        let mut failed: Vec<String> = conjuncts
            .failing()
            .into_iter()
            .map(|(c, v)| format!("{}={} ({})", c.as_str(), v.label(), v.detail()))
            .collect();
        failed.insert(
            0,
            format!(
                "add-dir sibling {sibling}: the dial permits minting its primary checkout \
                 {consulted_key}, but the primary-checkout mint's guards do not hold"
            ),
        );
        sibling_trust_not_landed(RULE_SIBLING_MINT_NOT_PERMITTED, failed, surface)
    } else if let Some(file) = config_file.as_deref() {
        // Every write here is underived — the consulted key IS conjunct 2's
        // subject, and it read untrusted — so it is stamped as the runner's own
        // and can never be derived FROM.
        let outcome = workspace_trust::ensure_runner_minted_trust_in(file, &consulted_key);
        write_outcome = Some(format!("{outcome:?}"));
        match &outcome {
            TrustOutcome::Trusted | TrustOutcome::AlreadyTrusted => {
                info!(
                    sibling = %sibling,
                    consulted_key = %consulted_key,
                    config_file = %file.display(),
                    outcome = ?outcome,
                    rule = decision.rule(),
                    dial = ?dial,
                    posture = ?posture,
                    posture_rule,
                    derivation = %conjuncts.derivation(),
                    "trust gate: GRANTED add-dir sibling trust (underived, stamped runner-minted) \
                     on the key the CLI consults for it, before exec"
                );
                return report(Some(consulted_key), decision, write_outcome, conjuncts);
            }
            TrustOutcome::Failed(e) => sibling_trust_not_landed(
                RULE_SIBLING_WRITE_DID_NOT_LAND,
                vec![format!(
                    "add-dir sibling {sibling}: writing {consulted_key} into {} FAILED: {e}",
                    file.display()
                )],
                surface,
            ),
            TrustOutcome::Skipped(why) => sibling_trust_not_landed(
                RULE_SIBLING_WRITE_DID_NOT_LAND,
                vec![format!(
                    "add-dir sibling {sibling}: writing {consulted_key} into {} was skipped ({why})",
                    file.display()
                )],
                surface,
            ),
        }
    } else {
        sibling_trust_not_landed(
            RULE_SIBLING_WRITE_DID_NOT_LAND,
            vec![format!(
                "add-dir sibling {sibling}: no account config file resolved to write \
                 {consulted_key} into"
            )],
            surface,
        )
    };

    match &decision {
        TrustGateDecision::Withhold { rule, failed } => warn!(
            sibling = %sibling,
            consulted_key = %consulted_key,
            rule,
            dial = ?dial,
            posture_rule,
            failed = %failed.join("; "),
            derivation = %conjuncts.derivation(),
            "trust gate: WITHHELD add-dir sibling trust — the child proceeds without it"
        ),
        TrustGateDecision::SpawnBlocked { rule, failed } => warn!(
            sibling = %sibling,
            consulted_key = %consulted_key,
            rule,
            dial = ?dial,
            posture_rule,
            surface = ?surface,
            failed = %failed.join("; "),
            derivation = %conjuncts.derivation(),
            "trust gate: SPAWN BLOCKED — trust for an add-dir sibling did not land, and the CLI \
             would park the session on its add-dir dialog"
        ),
        TrustGateDecision::AlreadyTrusted | TrustGateDecision::Grant { .. } => {}
    }
    report(Some(consulted_key), decision, write_outcome, conjuncts)
}

/// Real-git fixtures shared by the trust tests here and in
/// [`super::spawn_preconditions`], so the worktree layout both modules assert
/// on is built one way.
#[cfg(test)]
pub(crate) mod test_fixtures {
    use std::path::{Path, PathBuf};

    /// Run `git` in `dir`, scrubbed of the repo-selecting variables a git hook
    /// exports — without that, a `cargo test` run from a hook would init and
    /// add worktrees in the OUTER repository — and of the machine's global and
    /// system config, so a `commit.gpgsign` or `core.hooksPath` there cannot
    /// fail the fixture or run hooks inside it. The global path is a file that
    /// does not exist, which git reads as empty on every platform.
    pub(crate) fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env("GIT_CONFIG_GLOBAL", dir.join("no-global-gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A real primary + `git worktree add` fixture: `(tempdir, primary, worktree)`.
    pub(crate) fn linked_worktree_fixture(extra: &[&str]) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let primary = tmp.path().join("repo");
        std::fs::create_dir(&primary).unwrap();
        git(&primary, &["init", "-q"]);
        git(
            &primary,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "i",
            ],
        );
        let wt = tmp.path().join("wt");
        let mut args: Vec<&str> = extra.to_vec();
        args.extend(["worktree", "add", "-q", wt.to_str().unwrap()]);
        git(&primary, &args);
        (tmp, primary, wt)
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixtures::linked_worktree_fixture;
    use super::*;

    // ------------------------------------------------------ path_is_within

    /// `std::fs::canonicalize` answers `\\?\C:\…` on Windows, while a root built
    /// by `join` stays plain, so often exactly one side of a containment test
    /// is verbatim. These are pure strings, run through the lexical half
    /// directly: resolving the UNC spelling would dial a network host on
    /// Windows. On a non-Windows host a backslash is an ordinary character, so
    /// these assertions run on every CI OS without needing the Windows leg.
    #[test]
    fn lexical_containment_strips_the_verbatim_prefix_on_either_side() {
        // A verbatim child under a plain root: the verbatim half of the pair
        // #3315's Windows fixture produced. Its root also differed by an 8.3
        // short name, which only the resolved compare in `path_is_within` closes.
        assert!(lexically_within(
            Path::new(r"\\?\C:\ws\agent-worktrees\0f1\web"),
            Path::new(r"C:\ws\agent-worktrees"),
        ));
        // The inverse: a plain child under a verbatim root.
        assert!(lexically_within(
            Path::new(r"C:\ws\agent-worktrees\0f1\web"),
            Path::new(r"\\?\C:\ws\agent-worktrees"),
        ));
        // The UNC verbatim form against the plain UNC spelling.
        assert!(lexically_within(
            Path::new(r"\\?\UNC\srv\share\agent-worktrees\0f1\web"),
            Path::new(r"\\srv\share\agent-worktrees"),
        ));
        // Equality across spellings: a directory is within itself.
        let (a, b) = (Path::new(r"\\?\C:\ws\web"), Path::new(r"C:/ws/web/"));
        assert!(lexically_within(a, b) && lexically_within(b, a));
        // Stripping the prefix must not loosen the segment boundary.
        assert!(!lexically_within(
            Path::new(r"\\?\C:\ws\agent-worktrees-other\0f1\web"),
            Path::new(r"C:\ws\agent-worktrees"),
        ));
        assert!(!lexically_within(
            Path::new(r"\\?\C:\ws\elsewhere\web"),
            Path::new(r"C:\ws\agent-worktrees"),
        ));
        // An empty root contains nothing.
        assert!(!lexically_within(Path::new(r"\\?\C:\ws"), Path::new("")));
        // A `..` segment on either side is refused. A resolved path carries no
        // `..`, so this decides only for paths compared as given, when a side
        // does not resolve, and it fails closed.
        assert!(!lexically_within(
            Path::new(r"C:\ws\agent-worktrees\..\elsewhere\web"),
            Path::new(r"C:\ws\agent-worktrees"),
        ));
        assert!(!lexically_within(
            Path::new("/ws/agent-worktrees/../elsewhere/web"),
            Path::new("/ws/agent-worktrees"),
        ));
        assert!(!lexically_within(
            Path::new("/ws/x/../agent-worktrees/0f1"),
            Path::new("/ws/x/../agent-worktrees"),
        ));
    }

    /// On Windows the spelling compare folds case over the whole spelling,
    /// the drive letter and every name alike.
    #[cfg(windows)]
    #[test]
    fn lexical_containment_ignores_drive_case_on_windows() {
        assert!(lexically_within(
            Path::new(r"\\?\c:\WS\agent-worktrees\0f1"),
            Path::new(r"C:\ws\agent-worktrees"),
        ));
    }

    /// `same_resolved`, the compare the second reading of `path_is_within`
    /// makes between the resolved target of a root's entry and an ancestor of
    /// the resolved child, is exact on every OS. A case fold there would read
    /// a directory beside the target, or beside one of its ancestors as every
    /// pair here does, whose name folds to that directory's name (a
    /// case-sensitive place on Windows, or U+212A KELVIN SIGN against `k`) as
    /// that directory, so a tree beneath it would read as under the root. This
    /// pins the compare, not the reading's use of it: the filesystem tests of
    /// the reading run off Windows only. Pure paths: none of them need exist.
    #[test]
    fn the_entry_reading_compares_resolved_paths_exactly() {
        for path in [
            r"\\?\D:\data\worktrees-data\01a0-uuid",
            "/data/worktrees-data/01a0-uuid",
        ] {
            assert!(same_resolved(Path::new(path), Path::new(path)));
        }
        for (target, beside) in [
            (
                r"\\?\D:\data\worktrees-data\01a0-uuid",
                r"\\?\D:\data\Worktrees-Data\01a0-uuid",
            ),
            (
                r"\\?\D:\data\worktrees-data\01a0-uuid",
                "\\\\?\\D:\\data\\wor\u{212A}trees-data\\01a0-uuid",
            ),
            (
                "/data/worktrees-data/01a0-uuid",
                "/data/wor\u{212A}trees-data/01a0-uuid",
            ),
            (
                "/data/worktrees-data/01a0-uuid",
                "/data/Worktrees-Data/01a0-uuid",
            ),
        ] {
            assert!(
                !same_resolved(Path::new(target), Path::new(beside)),
                "{beside} is not {target}"
            );
        }
    }

    /// Off Windows a pair compared as given (a side did not resolve) is
    /// compared name by name once the verbatim prefix is stripped, so a `\`
    /// stays part of its name. Pure paths: none of them need exist.
    #[cfg(unix)]
    #[test]
    fn an_unresolved_pair_is_compared_name_by_name_off_windows() {
        let root = Path::new("/ws/qontinui-worktrees");
        assert!(unresolved_within(
            Path::new("/ws/qontinui-worktrees/0f1/web"),
            root
        ));
        assert!(unresolved_within(
            Path::new("/ws/qontinui-worktrees/"),
            root
        ));
        // Beside the root, under a name that begins with the root's and a `\`.
        assert!(!unresolved_within(
            Path::new(r"/ws/qontinui-worktrees\0f1/web"),
            root
        ));
        // The segment boundary holds.
        assert!(!unresolved_within(
            Path::new("/ws/qontinui-worktrees-old/0f1"),
            root
        ));
        // The verbatim prefix is stripped from either side.
        assert!(unresolved_within(
            Path::new("/ws/qontinui-worktrees/0f1/web"),
            Path::new(r"\\?\/ws/qontinui-worktrees"),
        ));
        assert!(unresolved_within(
            Path::new(r"\\?\/ws/qontinui-worktrees/0f1"),
            root
        ));
        // A child with a `..` segment is refused.
        assert!(!unresolved_within(
            Path::new("/ws/qontinui-worktrees/../x/web"),
            root
        ));
        // An empty root contains nothing.
        assert!(!unresolved_within(Path::new("/ws"), Path::new("")));
    }

    // ------------------------------------------------- allocation index lookup

    /// A miss in a PARTIAL index (the cursor walk stopped early) is UNKNOWN,
    /// not "coord holds no row"; the same miss in a COMPLETE index is `NoRow`.
    #[test]
    fn a_miss_in_a_partial_index_is_unavailable_not_no_row() {
        use crate::agent_worktree::custody::coord::CoordOwnership;
        let resp = serde_json::from_str(
            r#"{"sessions":[{"sessionId":"s1","ownerSessionState":"active",
                "worktrees":[{"worktreePath":"agent-worktrees/a/qontinui-runner",
                "repo":"qontinui-runner"}]}]}"#,
        )
        .unwrap();
        let whole = CoordOwnership::from_response(resp);
        assert!(matches!(
            lookup_in_index(
                &whole,
                "/w/agent-worktrees/a/qontinui-runner",
                "qontinui-runner"
            ),
            CoordRowLookup::Matched { .. }
        ));
        assert_eq!(
            lookup_in_index(
                &whole,
                "/w/agent-worktrees/b/qontinui-runner",
                "qontinui-runner"
            ),
            CoordRowLookup::NoRow
        );

        let partial = whole.with_partial(Some("stopped at the page bound".to_string()));
        assert!(matches!(
            lookup_in_index(
                &partial,
                "/w/agent-worktrees/a/qontinui-runner",
                "qontinui-runner"
            ),
            CoordRowLookup::Matched { .. }
        ));
        match lookup_in_index(
            &partial,
            "/w/agent-worktrees/b/qontinui-runner",
            "qontinui-runner",
        ) {
            CoordRowLookup::Unavailable { reason } => assert!(reason.contains("PARTIAL")),
            other => panic!("a miss in a partial index must be UNKNOWN, got {other:?}"),
        }
    }

    /// A partial index is cached for the SHORT TTL; a complete one for the
    /// full `DIAL_TTL`.
    #[test]
    fn a_partial_index_goes_stale_sooner_than_a_complete_one() {
        let between = PARTIAL_INDEX_TTL + Duration::from_secs(1);
        assert!(
            between < DIAL_TTL,
            "the partial TTL must be the shorter one"
        );
        assert!(cached_index_is_fresh(false, between));
        assert!(!cached_index_is_fresh(true, between));
        assert!(cached_index_is_fresh(true, PARTIAL_INDEX_TTL));
        assert!(!cached_index_is_fresh(
            false,
            DIAL_TTL + Duration::from_secs(1)
        ));
    }

    /// A fresh PARTIAL index never replaces a COMPLETE last-known-good one
    /// still within its preferred age; every other pairing takes the fetch.
    #[test]
    fn a_complete_cached_index_is_preferred_over_a_fresh_partial_one() {
        let young = DIAL_TTL + Duration::from_secs(1); // refetched, still preferred
        let old = COMPLETE_INDEX_PREFERRED_AGE + Duration::from_secs(1);
        // complete cached, partial fetched, within the preferred age -> keep
        assert_eq!(
            choose_index(Some((false, young)), true),
            IndexChoice::KeepCached
        );
        assert_eq!(
            choose_index(Some((false, COMPLETE_INDEX_PREFERRED_AGE)), true),
            IndexChoice::KeepCached
        );
        // ...past it -> the fresh partial wins
        assert_eq!(
            choose_index(Some((false, old)), true),
            IndexChoice::TakeFetched
        );
        // a complete fetch always wins
        assert_eq!(
            choose_index(Some((false, young)), false),
            IndexChoice::TakeFetched
        );
        assert_eq!(
            choose_index(Some((true, young)), false),
            IndexChoice::TakeFetched
        );
        // partial over partial: the newer one
        assert_eq!(
            choose_index(Some((true, young)), true),
            IndexChoice::TakeFetched
        );
        // nothing cached: take whatever came back
        assert_eq!(choose_index(None, true), IndexChoice::TakeFetched);
        assert_eq!(choose_index(None, false), IndexChoice::TakeFetched);
        // the preference window sits inside the last-known-good cap
        assert!(COMPLETE_INDEX_PREFERRED_AGE < MAX_DIAL_AGE);
    }

    // ---------------------------------------------------------------- dial

    #[test]
    fn dial_parses_the_authored_clause_shape() {
        assert_eq!(
            parse_autonomy_dial("preamble\n    implement_tier: proceed\ntrailing prose\n"),
            DialParse::Present(AutonomyTier::Proceed)
        );
        assert_eq!(
            parse_autonomy_dial("implement_tier: `draft-required`"),
            DialParse::Present(AutonomyTier::DraftRequired)
        );
        assert_eq!(
            parse_autonomy_dial("  implement_tier: ask-first  — and the prose names proceed too"),
            DialParse::Present(AutonomyTier::AskFirst)
        );
    }

    /// The parser run over the SHAPE THIS TENANT ACTUALLY SERVES, excerpted
    /// verbatim from `policy/security-and-autonomy` v6 (read 2026-09-06). The
    /// trap it pins: the prose immediately below the clause names all three
    /// tiers in backticks, so anything looser than a line-anchored parse would
    /// "find" a tier in the explanation rather than in the clause.
    #[test]
    fn the_parser_reads_the_clause_this_tenant_serves() {
        let body = "\
## clause: security-surface-implement-tier (operator-authored 2026-07-21)
    implement_tier: proceed

THE AUTONOMY DIAL. One of:
- `proceed` — implement and let it land like ordinary work.
- `draft-required` — implement fully, but open the PR with `gh pr create --draft`.
- `ask-first` — do not implement. Stop at a vetted plan and surface it.
";
        assert_eq!(
            parse_autonomy_dial(body),
            DialParse::Present(AutonomyTier::Proceed)
        );
        // …and the same document with the clause value tightened resolves the
        // other way, which is what makes the dial an operator lever at all.
        assert_eq!(
            parse_autonomy_dial(
                &body.replace("implement_tier: proceed", "implement_tier: ask-first")
            ),
            DialParse::Present(AutonomyTier::AskFirst)
        );
    }

    /// The three outcomes must stay distinguishable: a suppressed parse failure
    /// read as "unchanged" is the false-assurance mode coord's own `DialParse`
    /// exists to prevent.
    #[test]
    fn dial_keeps_unrecognised_absent_and_present_distinct() {
        assert_eq!(
            parse_autonomy_dial("implement_tier: procede"),
            DialParse::Unrecognised("procede".to_string())
        );
        assert_eq!(
            parse_autonomy_dial("implement_tier:   "),
            DialParse::Unrecognised(String::new())
        );
        assert_eq!(
            parse_autonomy_dial("a document that discusses proceed and ask-first in prose"),
            DialParse::Absent
        );
    }

    #[test]
    fn every_dial_resolution_maps_to_a_posture() {
        assert_eq!(
            posture_for(&DialResolution::Fresh {
                tier: AutonomyTier::Proceed
            })
            .0,
            EnforcementPosture::Report
        );
        assert_eq!(
            posture_for(&DialResolution::Fresh {
                tier: AutonomyTier::DraftRequired
            })
            .0,
            EnforcementPosture::Withhold
        );
        assert_eq!(
            posture_for(&DialResolution::Fresh {
                tier: AutonomyTier::AskFirst
            })
            .0,
            EnforcementPosture::Block
        );
        assert_eq!(
            posture_for(&DialResolution::Stale {
                tier: AutonomyTier::Proceed,
                age_secs: 300
            })
            .0,
            EnforcementPosture::Report,
            "a last-known-good tier still decides; it is flagged, not discarded"
        );
    }

    /// The dial's OWN absence — coord answered, the document states no readable
    /// tier — reads as the most conservative posture.
    #[test]
    fn the_dials_own_absence_is_most_conservative() {
        for dial in [
            DialResolution::Absent,
            DialResolution::Unrecognised {
                raw: "yolo".to_string(),
            },
        ] {
            assert_eq!(
                posture_for(&dial).0,
                EnforcementPosture::Block,
                "{dial:?} is the dial's own absence and must read as the most conservative posture"
            );
        }
    }

    /// A FAILED READ is not the dial's absence. It withholds the mint — which
    /// already honours the control this plan protects — without letting a coord
    /// outage or a cold cache stop every underived spawn on the fleet.
    #[test]
    fn a_failed_read_withholds_rather_than_blocking() {
        let (posture, rule) = posture_for(&DialResolution::Unresolved {
            error: "coord unreachable".to_string(),
        });
        assert_eq!(posture, EnforcementPosture::Withhold);
        assert_eq!(rule, "dial-unresolved-read");
        // …and it is still strictly more conservative than the landed behaviour.
        assert_ne!(posture, EnforcementPosture::Report);
    }

    /// …but an UNPAIRED runner is not an unreadable dial. It has no tenant, so
    /// there is no preference to honour. Collapsing the two is the
    /// absence-is-not-zero error this plan is about.
    #[test]
    fn unpaired_is_not_collapsed_into_unresolved() {
        assert_eq!(
            posture_for(&DialResolution::Unpaired).0,
            EnforcementPosture::Report
        );
        assert_ne!(
            posture_for(&DialResolution::Unpaired).0,
            posture_for(&DialResolution::Unresolved {
                error: "x".to_string()
            })
            .0,
            "an unpaired runner and a paired one whose read failed must not collapse"
        );
        assert_ne!(
            posture_for(&DialResolution::Unpaired).0,
            posture_for(&DialResolution::Absent).0,
            "…and neither of those is the dial's own absence"
        );
    }

    // ------------------------------------------------------------ conjunct 1

    fn matched() -> CoordRowLookup {
        CoordRowLookup::Matched {
            session_id: "s1".to_string(),
        }
    }
    fn unavailable() -> CoordRowLookup {
        CoordRowLookup::Unavailable {
            reason: "coord unreachable".to_string(),
        }
    }
    fn under_root() -> LocalWorktreeShape {
        LocalWorktreeShape::UnderAgentWorktreeRoot {
            parent: PathBuf::from("D:/w/qontinui-runner"),
            root: "coord-allocated".to_string(),
        }
    }

    #[test]
    fn a_coord_row_decides_conjunct_one_and_says_so() {
        let v = decide_worktree_conjunct(&matched(), &LocalWorktreeShape::NotALinkedWorktree);
        assert!(v.is_satisfied());
        assert_eq!(v.decided_by(), "coord_allocation_row");
    }

    #[test]
    fn a_coord_outage_falls_to_labelled_local_evidence() {
        let v = decide_worktree_conjunct(&unavailable(), &under_root());
        assert!(v.is_satisfied());
        assert_eq!(
            v.decided_by(),
            "local_worktree_layout",
            "the weaker evidence must be LABELLED, not laundered into a coord answer"
        );
    }

    #[test]
    fn a_plain_directory_fails_conjunct_one_even_with_no_coord() {
        let v = decide_worktree_conjunct(&unavailable(), &LocalWorktreeShape::NotALinkedWorktree);
        assert_eq!(v.label(), "failed");
    }

    /// coord answering "no row" while the tree sits under an agent-worktree root
    /// is a DISAGREEMENT, and a disagreement is UNKNOWN — never a confident
    /// failure and never a confident pass.
    #[test]
    fn coord_and_local_disagreeing_reads_unknown() {
        let v = decide_worktree_conjunct(&CoordRowLookup::NoRow, &under_root());
        assert_eq!(v.label(), "unknown");
    }

    #[test]
    fn an_undetermined_local_shape_is_never_a_pass() {
        let v = decide_worktree_conjunct(
            &unavailable(),
            &LocalWorktreeShape::Undetermined {
                reason: "unreadable".to_string(),
            },
        );
        assert_eq!(v.label(), "unknown");
        assert!(!v.is_satisfied());
    }

    // ----------------------------------------------------- gitdir + layout

    #[test]
    fn the_primary_checkout_is_read_off_the_gitdir_line() {
        assert_eq!(
            primary_checkout_from_gitdir(
                "gitdir: D:/qontinui-root/qontinui-runner/.git/worktrees/qontinui-runner32\n"
            ),
            Some(PathBuf::from("D:/qontinui-root/qontinui-runner"))
        );
        // Backslash spelling, which a hand-edited file can carry.
        assert_eq!(
            primary_checkout_from_gitdir(r"gitdir: D:\w\repo\.git\worktrees\wt1"),
            Some(PathBuf::from("D:/w/repo"))
        );
        // Not a linked worktree marker at all.
        assert_eq!(primary_checkout_from_gitdir("gitdir: D:/w/repo/.git"), None);
        assert_eq!(primary_checkout_from_gitdir("ref: refs/heads/main"), None);
        assert_eq!(primary_checkout_from_gitdir("gitdir:   "), None);
    }

    /// The measured shape that a depth-2 assumption misses: 24 of this fleet's
    /// allocated trees sit at `<root>/<agent-id>/<owner>/<repo>`.
    #[test]
    fn the_layout_check_is_depth_agnostic() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("agent-worktrees");
        let deep = root.join("01a0-uuid").join("qontinui").join("schemas");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(
            deep.join(".git"),
            "gitdir: D:/w/qontinui-schemas/.git/worktrees/wt9\n",
        )
        .unwrap();
        let roots = vec![("coord-allocated".to_string(), root)];
        match local_worktree_shape(&deep, &roots) {
            LocalWorktreeShape::UnderAgentWorktreeRoot { parent, root } => {
                assert_eq!(parent, PathBuf::from("D:/w/qontinui-schemas"));
                assert_eq!(root, "coord-allocated");
            }
            other => panic!("a three-segment allocated tree must still match: {other:?}"),
        }
    }

    /// A spawn into a SUBDIRECTORY of an allocated worktree must classify the
    /// worktree, not the subdirectory — otherwise conjunct 1 fails for every
    /// such spawn while `project_key` happily keys the same tree.
    #[test]
    fn a_subdirectory_of_a_worktree_classifies_the_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("agent-worktrees");
        let wt = root.join("01a0-uuid").join("qontinui-runner");
        let deep = wt.join("src-tauri").join("src");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(
            wt.join(".git"),
            "gitdir: D:/w/qontinui-runner/.git/worktrees/wt1\n",
        )
        .unwrap();
        let roots = vec![("coord-allocated".to_string(), root)];
        match local_worktree_shape(&deep, &roots) {
            LocalWorktreeShape::UnderAgentWorktreeRoot { parent, .. } => {
                assert_eq!(parent, PathBuf::from("D:/w/qontinui-runner"))
            }
            other => panic!("a subdirectory spawn must classify its worktree: {other:?}"),
        }
    }

    /// One directory under two spellings is still one directory: the root is
    /// itself a SYMLINK (a workspace whose whole `agent-worktrees` directory
    /// lives on another volume), and the tree is named by its resolved path,
    /// as `canonicalize` and git name it. A spelling-only compare reads the
    /// tree as outside every root, so conjunct 1's local reading cannot vouch
    /// for it. This is the shape of the Windows 8.3 failure (`RUNNER~1`
    /// against `runneradmin`), reproduced where a Linux CI leg can build it.
    #[cfg(unix)]
    #[test]
    fn a_tree_reached_through_a_symlinked_root_is_under_that_root() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("data-volume").join("agent-worktrees");
        let wt = real.join("01a0-uuid").join("qontinui-web");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            "gitdir: D:/w/qontinui-web/.git/worktrees/wt1\n",
        )
        .unwrap();
        let link = tmp.path().join("agent-worktrees");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let roots = vec![("coord-allocated".to_string(), link)];
        match local_worktree_shape(&wt, &roots) {
            LocalWorktreeShape::UnderAgentWorktreeRoot { parent, root } => {
                assert_eq!(parent, PathBuf::from("D:/w/qontinui-web"));
                assert_eq!(root, "coord-allocated");
            }
            other => panic!("a tree under a symlinked root must be under it: {other:?}"),
        }
    }

    /// The fleet's own layout for script allocations: the root is a real
    /// directory, and each allocation in it is a symlink onto a data volume,
    /// `<root>/<id>` → `<data>/<id>`. The tree is under the root by either
    /// spelling: through the root, as the allocation names it, and from the
    /// data volume, as `canonicalize` and git name it. A tree on the data
    /// volume that no entry of the root links to is not.
    #[cfg(unix)]
    #[test]
    fn a_tree_reached_through_a_per_allocation_link_is_under_that_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("agent-worktrees");
        std::fs::create_dir_all(&root).unwrap();
        let data = tmp.path().join("data").join("agent-worktrees");
        let tree_on_data = |id: &str| {
            let tree = data.join(id).join("qontinui-web");
            std::fs::create_dir_all(&tree).unwrap();
            std::fs::write(
                tree.join(".git"),
                "gitdir: D:/w/qontinui-web/.git/worktrees/wt1\n",
            )
            .unwrap();
            tree
        };
        let linked = tree_on_data("01a0-uuid");
        std::os::unix::fs::symlink(data.join("01a0-uuid"), root.join("01a0-uuid")).unwrap();
        let unlinked = tree_on_data("01b0-uuid");
        let roots = vec![("coord-allocated".to_string(), root.clone())];
        for spelled in [root.join("01a0-uuid").join("qontinui-web"), linked] {
            match local_worktree_shape(&spelled, &roots) {
                LocalWorktreeShape::UnderAgentWorktreeRoot { parent, root } => {
                    assert_eq!(parent, PathBuf::from("D:/w/qontinui-web"));
                    assert_eq!(root, "coord-allocated");
                }
                other => panic!(
                    "{} is an allocation of the root: {other:?}",
                    spelled.display()
                ),
            }
        }
        assert!(matches!(
            local_worktree_shape(&unlinked, &roots),
            LocalWorktreeShape::LinkedWorktreeElsewhere { .. }
        ));
    }

    /// Only an entry of the root whose target carries the entry's own name
    /// takes the root with it. A tree reached through any other link inside a
    /// root, an entry named otherwise or a link deeper in an allocation, is
    /// judged by where it resolves, under either spelling. At the Report
    /// posture conjunct 1 is what lets the primary-checkout mint fire, so a
    /// link dropped into a root must not make a tree elsewhere a mint source.
    #[cfg(unix)]
    #[test]
    fn a_tree_reached_through_any_other_link_in_a_root_is_judged_where_it_resolves() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("agent-worktrees");
        std::fs::create_dir_all(root.join("01d0-uuid")).unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        let tree = |id: &str| {
            let tree = elsewhere.join(id).join("qontinui-web");
            std::fs::create_dir_all(&tree).unwrap();
            std::fs::write(
                tree.join(".git"),
                "gitdir: D:/w/qontinui-web/.git/worktrees/wt1\n",
            )
            .unwrap();
            tree
        };
        // An entry of the root whose target is named otherwise.
        let renamed = tree("01c0-uuid");
        std::os::unix::fs::symlink(elsewhere.join("01c0-uuid"), root.join("alias")).unwrap();
        // A link one level down, inside an allocation directory.
        let deeper = tree("01e0-uuid");
        std::os::unix::fs::symlink(&deeper, root.join("01d0-uuid").join("qontinui-web")).unwrap();
        let roots = vec![("coord-allocated".to_string(), root.clone())];
        for spelled in [
            root.join("alias").join("qontinui-web"),
            renamed,
            root.join("01d0-uuid").join("qontinui-web"),
            deeper,
        ] {
            match local_worktree_shape(&spelled, &roots) {
                LocalWorktreeShape::LinkedWorktreeElsewhere { parent } => {
                    assert_eq!(parent, PathBuf::from("D:/w/qontinui-web"));
                }
                other => panic!("{} resolves outside the root: {other:?}", spelled.display()),
            }
        }
    }

    /// Off Windows a name may hold a `\`, and the trust keys' normalizer
    /// spells it as a separator. No reading may let that put a tree outside a
    /// root under it: a tree in a directory named `agent-worktrees\<id>`
    /// beside the root (reading 1), a tree in `<data>/vol/<id>` when the
    /// root's entry `<id>` links to a directory named `vol\<id>` (reading 2),
    /// or a tree in `qontinui-worktrees\<id>` beside a root that does not
    /// resolve, where the two are compared as given.
    #[cfg(unix)]
    #[test]
    fn a_tree_whose_path_differs_from_a_root_only_by_a_backslash_is_not_under_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("agent-worktrees");
        std::fs::create_dir_all(&root).unwrap();
        // Never created, so it does not resolve.
        let missing = tmp.path().join("qontinui-worktrees");
        let tree = |dir: PathBuf| {
            let tree = dir.join("qontinui-web");
            std::fs::create_dir_all(&tree).unwrap();
            std::fs::write(
                tree.join(".git"),
                "gitdir: D:/w/qontinui-web/.git/worktrees/wt1\n",
            )
            .unwrap();
            tree
        };
        // Reading 1: `<tmp>/agent-worktrees\01a0-uuid` spells `<root>/01a0-uuid`.
        let beside = tree(tmp.path().join(r"agent-worktrees\01a0-uuid"));
        // Reading 2: the entry `<root>/01b0-uuid` links to `<data>/vol\01b0-uuid`,
        // which spells `<data>/vol/01b0-uuid`, the tree's own allocation dir.
        let data = tmp.path().join("data");
        let allocated = tree(data.join("vol").join("01b0-uuid"));
        let decoy = data.join(r"vol\01b0-uuid");
        std::fs::create_dir_all(&decoy).unwrap();
        std::os::unix::fs::symlink(&decoy, root.join("01b0-uuid")).unwrap();
        // As given: `<tmp>/qontinui-worktrees\01c0-uuid` spells `<missing>/01c0-uuid`.
        let beside_missing = tree(tmp.path().join(r"qontinui-worktrees\01c0-uuid"));
        let roots = vec![
            ("coord-allocated".to_string(), root),
            ("runner-resolved".to_string(), missing),
        ];
        for spelled in [beside, allocated, beside_missing] {
            match local_worktree_shape(&spelled, &roots) {
                LocalWorktreeShape::LinkedWorktreeElsewhere { parent } => {
                    assert_eq!(parent, PathBuf::from("D:/w/qontinui-web"));
                }
                other => panic!("{} is not under a root: {other:?}", spelled.display()),
            }
        }
    }

    /// A root spelled in the verbatim form (`\\?\…`, what `canonicalize`
    /// returns on Windows) still contains a tree spelled plainly. Both are
    /// built from RESOLVED paths, so they differ by the prefix alone on every
    /// OS (a macOS temp dir resolves `/var` to `/private/var`). Off Windows
    /// `\\?\/…` names nothing, so the two are compared as given, the prefix
    /// stripped first. That is the arm whose spelling compare once kept the
    /// prefix as `//?/`.
    #[test]
    fn a_tree_under_a_verbatim_spelled_root_is_under_that_root() {
        use qontinui_runner_lib::instance_env::strip_verbatim_prefix;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("agent-worktrees");
        let wt = root.join("01a0-uuid").join("qontinui-web");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            "gitdir: D:/w/qontinui-web/.git/worktrees/wt1\n",
        )
        .unwrap();
        let plain = |p: &Path| strip_verbatim_prefix(&std::fs::canonicalize(p).unwrap());
        let verbatim_root = PathBuf::from(format!(r"\\?\{}", plain(&root).display()));
        let roots = vec![("runner-resolved".to_string(), verbatim_root)];
        match local_worktree_shape(&plain(&wt), &roots) {
            LocalWorktreeShape::UnderAgentWorktreeRoot { parent, root } => {
                assert_eq!(parent, PathBuf::from("D:/w/qontinui-web"));
                assert_eq!(root, "runner-resolved");
            }
            other => panic!("a tree under a verbatim-spelled root must be under it: {other:?}"),
        }
    }

    /// `<root>/../<x>` names a directory OUTSIDE the root, whatever its text
    /// begins with. A lexical compare read it as under the root, so a worktree
    /// made by hand beside the agent roots satisfied conjunct 1. Both sides
    /// resolve here, so `path_is_within` compares where they lead. The paths
    /// are compared as given only when a side does not resolve, and a `..` in
    /// either is then refused.
    #[test]
    fn a_tree_spelled_through_dot_dot_out_of_a_root_is_not_under_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("agent-worktrees");
        std::fs::create_dir_all(&root).unwrap();
        let outside = tmp.path().join("hand-rolled").join("qontinui-web");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join(".git"),
            "gitdir: D:/w/qontinui-web/.git/worktrees/wt1\n",
        )
        .unwrap();
        let spelled = root.join("..").join("hand-rolled").join("qontinui-web");
        let roots = vec![("coord-allocated".to_string(), root)];
        match local_worktree_shape(&spelled, &roots) {
            LocalWorktreeShape::LinkedWorktreeElsewhere { parent } => {
                assert_eq!(parent, PathBuf::from("D:/w/qontinui-web"));
            }
            other => panic!("a `..` spelling out of the root must not be under it: {other:?}"),
        }
    }

    /// The shape and the trust key must speak of one directory, and the key is
    /// made of the one a path RESOLVES to: a link inside an allocated tree is
    /// classified by the tree it leads into, a link into an allocated tree as
    /// that tree.
    #[cfg(unix)]
    #[test]
    fn a_path_through_a_link_is_classified_where_it_leads() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("agent-worktrees");
        let tree = |dir: PathBuf, of: &str| {
            std::fs::create_dir_all(dir.join("src")).unwrap();
            let line = format!("gitdir: D:/w/{of}/.git/worktrees/wt1\n");
            std::fs::write(dir.join(".git"), line).unwrap();
            dir
        };
        let allocated = tree(root.join("01a0-uuid").join("web"), "web");
        let by_hand = tree(tmp.path().join("by-hand"), "other");
        let plain = tmp.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        symlink(by_hand.join("src"), allocated.join("to-by-hand")).unwrap();
        symlink(&plain, allocated.join("to-plain")).unwrap();
        symlink(allocated.join("src"), tmp.path().join("into")).unwrap();
        let roots = vec![("coord-allocated".to_string(), root)];
        assert_eq!(
            local_worktree_shape(&allocated.join("to-by-hand"), &roots),
            LocalWorktreeShape::LinkedWorktreeElsewhere {
                parent: PathBuf::from("D:/w/other")
            }
        );
        assert_eq!(
            local_worktree_shape(&allocated.join("to-plain"), &roots),
            LocalWorktreeShape::NotALinkedWorktree
        );
        assert_eq!(
            local_worktree_shape(&tmp.path().join("into"), &roots),
            LocalWorktreeShape::UnderAgentWorktreeRoot {
                parent: PathBuf::from("D:/w/web"),
                root: "coord-allocated".to_string()
            }
        );
    }

    /// Where the path as written names the same tree, its spelling is kept:
    /// coord's ledger may record that one.
    #[test]
    fn the_judged_tree_keeps_the_spelling_of_the_spawn() {
        let (_tmp, _primary, wt) = linked_worktree_fixture(&[]);
        let deep = wt.join("src").join("deep");
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(judged_tree(&deep), wt);
        assert_eq!(judged_tree(&wt.join("not-there")), wt);
        #[cfg(unix)]
        {
            // Through a link a path resolves to another spelling than its own.
            let parent = wt.parent().unwrap();
            let alias = parent.join("alias");
            std::os::unix::fs::symlink(parent, &alias).unwrap();
            assert_eq!(judged_tree(&alias.join("wt/src/deep")), alias.join("wt"));
            assert_eq!(judged_tree(&alias), alias, "outside any repository");
        }
    }

    /// The fence's test over a worktree git itself made, on every OS.
    #[test]
    fn a_worktree_git_made_is_allocated_beneath_its_root_only() {
        let (tmp, primary, wt) = linked_worktree_fixture(&[]);
        let (_tmp2, _primary2, elsewhere) = linked_worktree_fixture(&[]);
        let within = wt.join("kept").join("agent-worktrees");
        std::fs::create_dir_all(&within).unwrap();
        let judge = |dir: &Path, second: &Path| {
            let root = |label: &str, dir: &Path| (label.to_string(), dir.to_path_buf());
            allocated_worktree(dir, &[root("first", tmp.path()), root("second", second)])
        };
        assert_eq!(judge(&wt, &primary), Ok(()));
        for (dir, second, why) in [
            (
                wt.as_path(),
                wt.as_path(),
                "holds the agent-worktree root second",
            ),
            (&wt, &within, "holds the agent-worktree root second"),
            (&primary, &wt, "own .git file"),
            (&elsewhere, &wt, "beneath no agent-worktree root"),
            (Path::new("wt"), &primary, "not an absolute path"),
        ] {
            let refused = judge(dir, second).unwrap_err();
            assert!(refused.contains(why), "{refused}");
        }
        // Outside the roots no git file is read, not even to say what it is.
        std::fs::write(elsewhere.join(".git"), "no link\n").unwrap();
        let refused = judge(&elsewhere, &primary).unwrap_err();
        assert!(
            refused.contains("beneath no agent-worktree root"),
            "{refused}"
        );
    }

    /// A `.git` line may name any place. It is followed only to an admin dir of
    /// the repository that one lies in, and nothing but a file git writes is
    /// opened there: a named pipe would hold the spawn up for good.
    #[cfg(unix)]
    #[test]
    fn a_git_line_is_followed_only_to_a_place_git_makes() {
        let (tmp, primary, wt) = linked_worktree_fixture(&[]);
        let pipe = |at: PathBuf| {
            let name = std::ffi::CString::new(at.to_str().unwrap()).unwrap();
            // SAFETY: a valid NUL-terminated path; mkfifo touches nothing else.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        };
        let place = |name: &str| {
            let dir = tmp.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        };
        let (anywhere, admin) = (place("anywhere"), place("x/.git/worktrees/pipe"));
        pipe(anywhere.join("commondir"));
        pipe(admin.join("commondir"));
        let long = place("x/.git/worktrees/long");
        let text = format!("../..\n{}", " ".repeat(300 * 1024));
        std::fs::write(long.join("commondir"), text).unwrap();
        // More than any memory holds. It takes no room on the disk.
        let huge = place("x/.git/worktrees/huge");
        let file = std::fs::File::create(huge.join("commondir")).unwrap();
        file.set_len(1 << 43).unwrap();
        // It calls itself an empty file and holds megabytes, where it can be read.
        let endless = place("x/.git/worktrees/endless");
        let kernel_file = Path::new("/proc/kallsyms");
        let readable = std::fs::File::open(kernel_file).is_ok_and(|file| {
            let mut start = std::io::Read::take(file, 300 * 1024);
            std::io::copy(&mut start, &mut std::io::sink()).is_ok_and(|n| n == 300 * 1024)
        });
        if readable {
            std::os::unix::fs::symlink(kernel_file, endless.join("commondir")).unwrap();
        }
        // The text of some other file, which a refusal must not repeat.
        let (other, other_back) = (place("x/.git/worktrees/o"), place("x/.git/worktrees/b"));
        std::fs::write(other.join("commondir"), "private text\n").unwrap();
        std::fs::write(other_back.join("commondir"), "../..\n").unwrap();
        std::fs::write(other_back.join("gitdir"), "private text\n").unwrap();
        let foreign = place("x/.git/worktrees/foreign");
        let line = |to: PathBuf| format!("{}\n", to.display());
        std::fs::write(foreign.join("commondir"), line(primary.join(".git"))).unwrap();
        std::fs::write(foreign.join("gitdir"), line(wt.join(".git"))).unwrap();
        let roots = [("root".to_string(), tmp.path().to_path_buf())];
        // On a thread, so that a reader that waits fails the test.
        let refused = |wt: &Path| {
            let (wt, roots) = (wt.to_path_buf(), roots.clone());
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(allocated_worktree(&wt, &roots)));
            let answer = rx.recv_timeout(Duration::from_secs(20));
            answer.expect("the reader waits").unwrap_err()
        };
        for (leads_to, why) in [
            (&anywhere, "is not a worktree admin dir"),
            (&admin, "commondir: not a file git writes"),
            (&long, "commondir: not a file git writes"),
            (&foreign, "not the .git it lies in"),
            (&huge, "commondir: not a file git writes"),
            (&endless, "commondir: not a file git writes"),
            (&other, "could not resolve what"),
            (&other_back, "could not resolve what"),
        ] {
            if leads_to == &endless && !readable {
                continue;
            }
            let text = format!("gitdir: {}", line(leads_to.clone()));
            std::fs::write(wt.join(".git"), text).unwrap();
            let refusal = refused(&wt);
            assert!(refusal.contains(why), "{refusal}");
            assert!(!refusal.contains("private text"), "{refusal}");
        }
        // The other two readers take the tree's own `.git` the same way.
        std::fs::remove_file(wt.join(".git")).unwrap();
        pipe(wt.join(".git"));
        let (tx, rx) = std::sync::mpsc::channel();
        let (tree, roots) = (wt.clone(), roots.clone());
        std::thread::spawn(move || {
            let shape = local_worktree_shape(&tree, &roots);
            tx.send((
                shape,
                super::super::spawn_preconditions::explicit_trust_for(&tree, None),
            ))
        });
        let (shape, explicit) = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the reader waits");
        assert!(
            matches!(shape, LocalWorktreeShape::Undetermined { .. }),
            "{shape:?}"
        );
        assert_eq!(explicit, None);
    }

    /// Everything on a machine or drive lies beneath its file-system root, so a
    /// variable that names one names no worktree root.
    #[test]
    fn a_filesystem_root_is_no_agent_worktree_root() {
        let amb = crate::test_env::isolated_ambient();
        std::env::remove_var("COORD_WORKTREE_ROOT");
        let labels = || -> Vec<String> {
            let roots = agent_worktree_roots();
            roots.into_iter().map(|(label, _)| label).collect()
        };
        std::env::set_var("QONTINUI_WORKTREE_ROOT", amb.dir());
        assert_eq!(labels(), ["runner-resolved", "coord-allocated"]);
        let whole = amb.dir().ancestors().last().unwrap().to_path_buf();
        std::env::set_var("QONTINUI_WORKTREE_ROOT", &whole);
        assert_eq!(labels(), ["coord-allocated"]);
        #[cfg(unix)]
        {
            let link = amb.dir().join("leads-to-the-whole");
            std::os::unix::fs::symlink(&whole, &link).unwrap();
            std::env::set_var("QONTINUI_WORKTREE_ROOT", link);
            assert_eq!(labels(), ["coord-allocated"]);
        }
    }

    #[test]
    fn a_primary_checkout_is_not_a_linked_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        assert_eq!(
            local_worktree_shape(&repo, &[]),
            LocalWorktreeShape::NotALinkedWorktree
        );
    }

    #[test]
    fn a_hand_rolled_worktree_outside_every_root_is_named_as_such() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("_wt-hand");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: D:/w/repo/.git/worktrees/hand\n").unwrap();
        let roots = vec![(
            "coord-allocated".to_string(),
            tmp.path().join("agent-worktrees"),
        )];
        assert!(matches!(
            local_worktree_shape(&wt, &roots),
            LocalWorktreeShape::LinkedWorktreeElsewhere { .. }
        ));
    }

    // ------------------------------------------------------------ conjunct 2

    #[test]
    fn an_untrusted_parent_fails_conjunct_two() {
        let v = decide_parent_conjunct(Some(Path::new(".")), |_| TrustVerdict::Untrusted {
            reason: "no entry for this project key",
        });
        // `.` is relative, so the key is underivable → UNKNOWN, which is also
        // not a pass. Exercise the trusted/untrusted arms against a real dir.
        assert!(!v.is_satisfied());

        let tmp = tempfile::tempdir().unwrap();
        let untrusted = decide_parent_conjunct(Some(tmp.path()), |_| TrustVerdict::Untrusted {
            reason: "hasTrustDialogAccepted is explicitly false",
        });
        assert_eq!(untrusted.label(), "failed");
        assert!(untrusted.detail().contains("inherited, never"));
    }

    #[test]
    fn a_trusted_parent_satisfies_conjunct_two() {
        let tmp = tempfile::tempdir().unwrap();
        let v = decide_parent_conjunct(Some(tmp.path()), |_| TrustVerdict::Trusted);
        assert!(v.is_satisfied());
        assert_eq!(v.decided_by(), "parent_project_key");
    }

    #[test]
    fn an_unreadable_parent_config_is_unknown_not_a_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let v = decide_parent_conjunct(Some(tmp.path()), |_| TrustVerdict::Unknown {
            reason: "config did not parse".to_string(),
        });
        assert_eq!(v.label(), "unknown");
        assert!(!v.is_satisfied());
    }

    #[test]
    fn no_parent_repo_is_unknown() {
        let v = decide_parent_conjunct(None, |_| TrustVerdict::Trusted);
        assert_eq!(v.label(), "unknown");
    }

    // ------------------------------------------------------------ conjunct 3

    #[test]
    fn conjunct_three_compares_the_two_resolutions() {
        let a = PathBuf::from("D:/acc/one/.claude.json");
        let b = PathBuf::from("D:/acc/two/.claude.json");
        assert!(decide_config_dir_conjunct(Some(&a), Some(&a)).is_satisfied());
        assert_eq!(
            decide_config_dir_conjunct(Some(&a), Some(&b)).label(),
            "failed"
        );
        assert_eq!(
            decide_config_dir_conjunct(Some(&a), None).label(),
            "unknown"
        );
    }

    /// Conjunct 3, as [`derive_conjuncts`] decides it for a spawn, resolves
    /// each config file's DIRECTORY, not the file. A write target spelled
    /// through a symlinked account dir is the file the child reads. A config
    /// file that is a symlink onto the child's is not: the grant's atomic
    /// rename would replace the link, and the child would never read the key.
    #[cfg(unix)]
    #[test]
    fn conjunct_three_resolves_the_account_dir_but_not_a_linked_config_file() {
        let tmp = tempfile::tempdir().unwrap();
        let acct = tmp.path().join("acct");
        std::fs::create_dir_all(&acct).unwrap();
        let child_reads = acct.join(".claude.json");
        std::fs::write(&child_reads, "{}").unwrap();
        let acct_link = tmp.path().join("acct-link");
        std::os::unix::fs::symlink(&acct, &acct_link).unwrap();
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&child_reads, other.join(".claude.json")).unwrap();
        let conjunct_three = |write_target: &Path| {
            derive_conjuncts(
                tmp.path(),
                &CoordRowLookup::NoRow,
                &[],
                Some(write_target),
                Some(&child_reads),
                |_| TrustVerdict::Untrusted {
                    reason: "no entry for this project key",
                },
            )
            .0
            .config_dir_pinned
        };
        let through_link = conjunct_three(&acct_link.join(".claude.json"));
        assert!(through_link.is_satisfied(), "{through_link:?}");
        assert_eq!(
            conjunct_three(&other.join(".claude.json")).label(),
            "failed"
        );
    }

    // -------------------------------------------------------- the decision

    fn conj(a: bool, b: bool, c: bool) -> Conjuncts {
        let mk = |ok: bool| {
            if ok {
                ConjunctVerdict::Satisfied {
                    decided_by: "test",
                    detail: String::new(),
                }
            } else {
                ConjunctVerdict::Failed {
                    decided_by: "test",
                    detail: "test failure".to_string(),
                }
            }
        };
        Conjuncts {
            coord_worktree_row: mk(a),
            parent_repo_trusted: mk(b),
            config_dir_pinned: mk(c),
        }
    }

    fn untrusted() -> TrustVerdict {
        TrustVerdict::Untrusted {
            reason: "no entry for this project key",
        }
    }

    /// An already-trusted target mints nothing, so no dial position can block
    /// it. This is what keeps the strict arm from breaking ordinary spawns.
    #[test]
    fn already_trusted_is_never_gated_at_any_posture() {
        for posture in [
            EnforcementPosture::Report,
            EnforcementPosture::Withhold,
            EnforcementPosture::Block,
        ] {
            assert_eq!(
                decide(&TrustVerdict::Trusted, &conj(false, false, false), posture),
                TrustGateDecision::AlreadyTrusted
            );
        }
    }

    // ------------------------------------- the primary-checkout (explicit) key

    /// The defect this closes: the worktree key already reads trusted, the
    /// primary checkout does not, and the CLI's explicit-trust reading keys on
    /// the primary — so it must be minted, on the `Report` arm only.
    #[test]
    fn primary_checkout_is_minted_when_only_the_worktree_key_is_trusted() {
        let d = decide(
            &TrustVerdict::Trusted,
            &conj(true, false, true),
            EnforcementPosture::Report,
        );
        assert!(mints_primary_checkout_trust(
            &d,
            &conj(true, false, true),
            EnforcementPosture::Report,
            true
        ));
    }

    #[test]
    fn primary_checkout_is_minted_alongside_an_underived_worktree_grant() {
        let c = conj(true, false, true);
        let d = decide(&untrusted(), &c, EnforcementPosture::Report);
        assert_eq!(d.rule(), "dial-permits-underived-mint");
        assert!(mints_primary_checkout_trust(
            &d,
            &c,
            EnforcementPosture::Report,
            true
        ));
    }

    /// Nothing to mint when the primary already reads trusted.
    #[test]
    fn primary_checkout_is_not_minted_when_already_trusted() {
        let c = conj(true, true, true);
        let d = decide(&untrusted(), &c, EnforcementPosture::Report);
        assert!(!mints_primary_checkout_trust(
            &d,
            &c,
            EnforcementPosture::Report,
            true
        ));
    }

    /// A stricter dial still gets the dialog it asked for: the primary's trust is
    /// created, never derived, so only `Report` may mint it — even when the
    /// worktree key itself already reads trusted.
    #[test]
    fn primary_checkout_is_never_minted_off_the_report_arm() {
        let c = conj(true, false, true);
        for posture in [EnforcementPosture::Withhold, EnforcementPosture::Block] {
            for trust in [TrustVerdict::Trusted, untrusted()] {
                let d = decide(&trust, &c, posture);
                assert!(
                    !mints_primary_checkout_trust(&d, &c, posture, true),
                    "{posture:?} {trust:?}"
                );
            }
        }
    }

    /// Conjunct 1 gates the mint: a hand-rolled linked worktree is not coord's.
    #[test]
    fn primary_checkout_is_not_minted_without_the_coord_worktree_conjunct() {
        let c = conj(false, false, true);
        let d = decide(&untrusted(), &c, EnforcementPosture::Report);
        assert!(!mints_primary_checkout_trust(
            &d,
            &c,
            EnforcementPosture::Report,
            true
        ));
    }

    #[test]
    fn verified_primary_checkout_accepts_a_real_linked_worktree() {
        let (_tmp, primary, wt) = linked_worktree_fixture(&[]);
        let (resolved, key) = verified_primary_checkout(&wt.join(".")).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&primary).unwrap());
        assert_eq!(key, workspace_trust::project_key(&primary).unwrap());
    }

    /// git >= 2.48 can write RELATIVE gitdir lines (`worktree.useRelativePaths`);
    /// they resolve against the file holding them, never the runner's cwd. The
    /// links are rewritten by hand so this runs on any git version.
    #[test]
    fn verified_primary_checkout_accepts_a_relative_path_worktree() {
        let (_tmp, primary, wt) = linked_worktree_fixture(&[]);
        let admin = primary.join(".git/worktrees/wt");
        std::fs::write(wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();
        std::fs::write(admin.join("gitdir"), "../../../../wt/.git\n").unwrap();
        let (_, key) = verified_primary_checkout(&wt).unwrap();
        assert_eq!(key, workspace_trust::project_key(&primary).unwrap());
    }

    /// A `.git` file edited to point at ANOTHER repo's worktree admin dir must
    /// not get that repo trusted: the admin dir's back-pointer names its own
    /// worktree, not ours.
    #[test]
    fn verified_primary_checkout_refuses_a_forged_gitdir_line() {
        let (_tmp, _primary, wt) = linked_worktree_fixture(&[]);
        let (_tmp2, victim, _victim_wt) = linked_worktree_fixture(&[]);
        let admin = std::fs::read_dir(victim.join(".git/worktrees"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        let err = verified_primary_checkout(&wt).unwrap_err();
        assert!(err.contains("not at this worktree"), "{err}");
    }

    /// The `$HOME` shape: a hand-made "admin dir" that is not under any
    /// `<primary>/.git/worktrees` is refused before its commondir is believed.
    #[test]
    fn verified_primary_checkout_refuses_a_fake_admin_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let fake_admin = home.join("admin");
        std::fs::create_dir_all(&fake_admin).unwrap();
        std::fs::create_dir(home.join(".git")).unwrap();
        std::fs::write(fake_admin.join("commondir"), "..\n").unwrap();
        let wt = tmp.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", fake_admin.display()),
        )
        .unwrap();
        std::fs::write(
            fake_admin.join("gitdir"),
            format!("{}\n", wt.join(".git").display()),
        )
        .unwrap();
        let err = verified_primary_checkout(&wt).unwrap_err();
        assert!(err.contains("is not a worktree admin dir"), "{err}");
    }

    #[test]
    fn verified_primary_checkout_refuses_a_non_worktree_target() {
        let (_tmp, primary, _wt) = linked_worktree_fixture(&[]);
        let err = verified_primary_checkout(&primary).unwrap_err();
        assert!(err.contains("not a linked worktree"), "{err}");
    }

    /// Conjunct 3 gates the mint: a write into an account the child will not
    /// read would create trust for nothing.
    #[test]
    fn primary_checkout_is_not_minted_when_the_config_dir_is_not_pinned() {
        let c = conj(true, false, false);
        let d = decide(&TrustVerdict::Trusted, &c, EnforcementPosture::Report);
        assert!(!mints_primary_checkout_trust(
            &d,
            &c,
            EnforcementPosture::Report,
            true
        ));
    }

    /// A fixture worktree plus an account config, for driving [`finish`].
    fn finish_fixture(
        projects: serde_json::Value,
    ) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, String) {
        let (tmp, primary, wt) = linked_worktree_fixture(&[]);
        let acct = tmp.path().join("acct");
        std::fs::create_dir(&acct).unwrap();
        let cfg = acct.join(workspace_trust::CONFIG_FILE);
        std::fs::write(
            &cfg,
            serde_json::json!({ "projects": projects }).to_string(),
        )
        .unwrap();
        let acct = acct.to_string_lossy().into_owned();
        (tmp, primary, wt, cfg, acct)
    }

    fn run_finish(wt: &Path, acct: &str, tier: AutonomyTier) -> TrustGateReport {
        let cwd = wt.to_string_lossy().into_owned();
        let trust =
            crate::claude_session::spawn_preconditions::trust_precondition(&cwd, Some(acct));
        finish(
            &cwd,
            &trust.verdict,
            Some(acct),
            Some(acct),
            CoordRowLookup::Matched {
                session_id: "test".to_string(),
            },
            DialResolution::Override { tier },
            SpawnSurface::NonInteractive,
        )
    }

    /// Under the permissive dial the worktree key AND the primary key are
    /// minted, both stamped as the runner's own.
    #[test]
    fn finish_mints_and_stamps_the_primary_under_report() {
        let (_tmp, primary, wt, cfg, acct) = finish_fixture(serde_json::json!({}));
        let r = run_finish(&wt, &acct, AutonomyTier::Proceed);
        assert_eq!(r.decision.rule(), "dial-permits-underived-mint");
        let pk = workspace_trust::project_key(&primary).unwrap();
        let wk = workspace_trust::project_key(&wt).unwrap();
        assert_eq!(
            crate::claude_session::spawn_preconditions::trust_verdict_in(&cfg, &pk),
            TrustVerdict::Trusted
        );
        assert!(workspace_trust::is_runner_minted(&cfg, &pk));
        assert!(workspace_trust::is_runner_minted(&cfg, &wk));
    }

    /// The spawn instrument's explicit-trust reading keys the very entry this
    /// gate mints: untrusted before `finish`, trusted after, same key. If the
    /// two ever derived the primary differently, the reading would stay
    /// `untrusted` here.
    #[test]
    fn the_explicit_trust_reading_keys_the_entry_finish_mints() {
        use crate::claude_session::spawn_preconditions::explicit_trust_for;
        let (_tmp, _primary, wt, cfg, acct) = finish_fixture(serde_json::json!({}));
        let before = explicit_trust_for(&wt, Some(cfg.as_path())).unwrap();
        assert!(matches!(before.verdict, TrustVerdict::Untrusted { .. }));

        let r = run_finish(&wt, &acct, AutonomyTier::Proceed);
        assert_eq!(r.primary_checkout_write_outcome.as_deref(), Some("Trusted"));

        let after = explicit_trust_for(&wt, Some(cfg.as_path())).unwrap();
        assert_eq!(after.primary_key, before.primary_key);
        assert_eq!(after.verdict, TrustVerdict::Trusted);
    }

    /// The laundering sequence: a stamped primary does not satisfy conjunct 2
    /// under a stricter dial, so nothing is written.
    #[test]
    fn finish_does_not_derive_from_a_stamped_primary_under_withhold() {
        let (_tmp, primary, wt, cfg, acct) = finish_fixture(serde_json::json!({}));
        let pk = workspace_trust::project_key(&primary).unwrap();
        workspace_trust::ensure_runner_minted_trust_in(&cfg, &pk);
        let before = std::fs::read(&cfg).unwrap();
        let r = run_finish(&wt, &acct, AutonomyTier::DraftRequired);
        assert!(!r.conjuncts.parent_repo_trusted.is_satisfied());
        assert!(
            matches!(r.decision, TrustGateDecision::Withhold { .. }),
            "{:?}",
            r.decision
        );
        assert_eq!(std::fs::read(&cfg).unwrap(), before);
    }

    /// `finish` itself marks a PTY block that rests on an UNREAD dial, and
    /// leaves one on a dial that was read unmarked, so a caller holding only
    /// the refusal text can tell a failed read from a standing verdict.
    #[test]
    fn finish_marks_a_pty_block_on_an_unread_dial_and_only_that() {
        let (_tmp, _primary, wt, _cfg, acct) = finish_fixture(serde_json::json!({}));
        let cwd = wt.to_string_lossy().into_owned();
        let run = |dial: DialResolution| {
            let trust =
                crate::claude_session::spawn_preconditions::trust_precondition(&cwd, Some(&acct));
            finish(
                &cwd,
                &trust.verdict,
                Some(&acct),
                Some(&acct),
                CoordRowLookup::Matched {
                    session_id: "test".to_string(),
                },
                dial,
                SpawnSurface::InteractivePty,
            )
            .decision
            .refusal()
            .expect("an underived mint on a PTY under a withholding dial is a block")
        };
        let unread = run(DialResolution::Unresolved {
            error: "coord unreachable".to_string(),
        });
        assert!(refusal_rests_on_unread_dial(&unread), "{unread}");
        let read = run(DialResolution::Fresh {
            tier: AutonomyTier::DraftRequired,
        });
        assert!(!refusal_rests_on_unread_dial(&read), "{read}");
    }

    /// Drive the add-dir sibling core for the fixture worktree, which sits
    /// OUTSIDE every agent-worktree root (conjunct 1 is UNKNOWN for it).
    fn run_sibling(
        wt: &Path,
        acct: &str,
        tier: AutonomyTier,
        surface: SpawnSurface,
    ) -> SiblingTrustReport {
        finish_add_dir_sibling(
            &wt.to_string_lossy(),
            Some(acct),
            DialResolution::Override { tier },
            surface,
        )
    }

    /// The permissive dial alone does not mint a sibling's primary key: the
    /// primary-checkout mint's guards must hold too. A hand-rolled linked
    /// worktree outside every agent-worktree root fails conjunct 1, so on a
    /// PTY the sibling is refused under its own rule and nothing is written.
    #[test]
    fn a_sibling_whose_mint_guards_fail_is_refused_on_a_pty_and_nothing_written() {
        let (_tmp, primary, wt, cfg, acct) = finish_fixture(serde_json::json!({}));
        let before = std::fs::read(&cfg).unwrap();
        let r = run_sibling(
            &wt,
            &acct,
            AutonomyTier::Proceed,
            SpawnSurface::InteractivePty,
        );
        assert!(
            matches!(
                r.decision,
                TrustGateDecision::SpawnBlocked {
                    rule: RULE_SIBLING_MINT_NOT_PERMITTED,
                    ..
                }
            ),
            "{:?}",
            r.decision
        );
        assert_eq!(
            r.consulted_key.as_deref(),
            Some(workspace_trust::project_key(&primary).unwrap().as_str())
        );
        assert!(is_spawn_blocked_refusal(&r.decision.refusal().unwrap()));
        assert!(r.write_outcome.is_none());
        assert_eq!(std::fs::read(&cfg).unwrap(), before);
    }

    /// On a `--print` child the same not-landed grant WITHHOLDS rather than
    /// blocks: that child degrades instead of hanging on the dialog.
    #[test]
    fn a_sibling_whose_mint_guards_fail_withholds_on_a_print_child() {
        let (_tmp, _primary, wt, cfg, acct) = finish_fixture(serde_json::json!({}));
        let before = std::fs::read(&cfg).unwrap();
        let r = run_sibling(
            &wt,
            &acct,
            AutonomyTier::Proceed,
            SpawnSurface::NonInteractive,
        );
        assert!(
            matches!(
                r.decision,
                TrustGateDecision::Withhold {
                    rule: RULE_SIBLING_MINT_NOT_PERMITTED,
                    ..
                }
            ),
            "{:?}",
            r.decision
        );
        assert!(r.decision.allows_spawn());
        assert_eq!(std::fs::read(&cfg).unwrap(), before);
    }

    /// The withholding dial: a block on a PTY, a withhold on a `--print`
    /// child — the cwd matrix's surface mapping, applied to the sibling.
    #[test]
    fn a_sibling_under_a_withholding_dial_blocks_a_pty_and_withholds_a_print_child() {
        let (_tmp, _primary, wt, _cfg, acct) = finish_fixture(serde_json::json!({}));
        let pty = run_sibling(
            &wt,
            &acct,
            AutonomyTier::DraftRequired,
            SpawnSurface::InteractivePty,
        );
        assert!(
            matches!(pty.decision, TrustGateDecision::SpawnBlocked { .. }),
            "{:?}",
            pty.decision
        );
        let print = run_sibling(
            &wt,
            &acct,
            AutonomyTier::DraftRequired,
            SpawnSurface::NonInteractive,
        );
        assert!(
            matches!(
                print.decision,
                TrustGateDecision::Withhold {
                    rule: "dial-withholds-underived-mint",
                    ..
                }
            ),
            "{:?}",
            print.decision
        );
    }

    /// A forged sibling link withholds on a `--print` child (and names the
    /// unverified rule) — it still never mints.
    #[test]
    fn a_forged_sibling_withholds_on_a_print_child_and_never_mints() {
        let (_tmp, _primary, wt, cfg, acct) = finish_fixture(serde_json::json!({}));
        let (_tmp2, victim, _vwt) = linked_worktree_fixture(&[]);
        let admin = std::fs::read_dir(victim.join(".git/worktrees"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        let before = std::fs::read(&cfg).unwrap();
        let r = run_sibling(
            &wt,
            &acct,
            AutonomyTier::Proceed,
            SpawnSurface::NonInteractive,
        );
        assert!(
            matches!(
                r.decision,
                TrustGateDecision::Withhold {
                    rule: RULE_SIBLING_PRIMARY_UNVERIFIED,
                    ..
                }
            ),
            "{:?}",
            r.decision
        );
        assert!(r.consulted_key.is_none());
        assert_eq!(std::fs::read(&cfg).unwrap(), before);
    }

    /// A sibling reached through a link is judged where the link leads: into a
    /// subdirectory of a forged worktree, which as spelled lies in no
    /// repository, and out of a worktree into a plain directory.
    #[cfg(unix)]
    #[test]
    fn a_sibling_behind_a_link_is_judged_where_it_leads() {
        use std::os::unix::fs::symlink;
        let (tmp, _primary, wt, cfg, acct) = finish_fixture(serde_json::json!({}));
        let sibling = |dir: &Path| {
            let (tier, surface) = (AutonomyTier::Proceed, SpawnSurface::NonInteractive);
            run_sibling(dir, &acct, tier, surface)
        };
        let plain = tmp.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        workspace_trust::ensure_trusted_in(&cfg, &workspace_trust::project_key(&plain).unwrap());
        symlink(&plain, wt.join("to-plain")).unwrap();
        let r = sibling(&wt.join("to-plain"));
        assert!(
            matches!(r.decision, TrustGateDecision::AlreadyTrusted),
            "{:?}",
            r.decision
        );

        std::fs::write(wt.join(".git"), "gitdir: /nowhere/.git/worktrees/x\n").unwrap();
        std::fs::create_dir(wt.join("sub")).unwrap();
        symlink(wt.join("sub"), tmp.path().join("to-forged")).unwrap();
        let r = sibling(&tmp.path().join("to-forged"));
        assert!(
            matches!(
                r.decision,
                TrustGateDecision::Withhold {
                    rule: RULE_SIBLING_PRIMARY_UNVERIFIED,
                    ..
                }
            ),
            "{:?}",
            r.decision
        );
    }

    /// A human-trusted primary IS a derivation source: the worktree grant is
    /// derived, left unstamped, and no primary mint is needed.
    #[test]
    fn finish_derives_from_a_human_trusted_primary_without_stamping() {
        let (_tmp, primary, wt, cfg, acct) = finish_fixture(serde_json::json!({}));
        let pk = workspace_trust::project_key(&primary).unwrap();
        workspace_trust::ensure_trusted_in(&cfg, &pk);
        let r = run_finish(&wt, &acct, AutonomyTier::DraftRequired);
        assert_eq!(r.decision.rule(), "derived-from-parent-repo-trust");
        assert!(r.primary_checkout_write_outcome.is_none());
        let wk = workspace_trust::project_key(&wt).unwrap();
        assert!(!workspace_trust::is_runner_minted(&cfg, &wk));
    }

    /// Conjunct 2 cannot be satisfied by pointing the `.git` line at some OTHER
    /// repo a human trusted: the parsed parent must be the verified primary.
    #[test]
    fn finish_ignores_a_forged_parent_for_conjunct_two() {
        let (_tmp, _primary, wt, cfg, acct) = finish_fixture(serde_json::json!({}));
        let (_tmp2, victim, _vwt) = linked_worktree_fixture(&[]);
        let vk = workspace_trust::project_key(&victim).unwrap();
        workspace_trust::ensure_trusted_in(&cfg, &vk);
        // Keep the admin link intact but make the `.git` line NAME the victim.
        let raw = std::fs::read_to_string(wt.join(".git")).unwrap();
        let admin = raw
            .trim()
            .strip_prefix("gitdir:")
            .unwrap()
            .trim()
            .to_string();
        let name = Path::new(&admin)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}/.git/worktrees/{name}\n", victim.display()),
        )
        .unwrap();
        let r = run_finish(&wt, &acct, AutonomyTier::DraftRequired);
        assert!(
            !r.conjuncts.parent_repo_trusted.is_satisfied(),
            "{:?}",
            r.conjuncts
        );
        assert!(!matches!(r.decision, TrustGateDecision::Grant { .. }));
    }

    /// Both kinds of evidence for conjunct 1 speak of the tree the trust key
    /// names, and no other tree's primary checkout is minted.
    #[cfg(unix)]
    #[test]
    fn a_link_out_of_an_allocated_tree_mints_no_primary_it_leads_to() {
        use crate::agent_worktree::custody::coord::CoordOwnership;
        use std::os::unix::fs::symlink;
        let _amb = crate::test_env::isolated_ambient();
        let (tmp, _primary, wt, cfg, acct) = finish_fixture(serde_json::json!({}));
        // The allocation's folder lies elsewhere, and the root has a link to it.
        let root = tmp.path().join("agent-worktrees");
        std::fs::create_dir(&root).unwrap();
        let id = tmp.path().file_name().unwrap().to_str().unwrap();
        symlink(tmp.path(), root.join(id)).unwrap();
        std::env::set_var("QONTINUI_WORKTREE_ROOT", &root);
        let alias = tmp.path().join("alias");
        symlink(&wt, &alias).unwrap();
        let (_tmp2, other, by_hand) = linked_worktree_fixture(&[]);
        std::fs::create_dir(by_hand.join("sub")).unwrap();
        let link = wt.join("link");
        symlink(by_hand.join("sub"), &link).unwrap();
        // A link in the place of a second tree that coord allocated.
        let gone = tmp.path().join("gone");
        symlink(&by_hand, &gone).unwrap();
        let other = workspace_trust::project_key(&other).unwrap();
        let rows = |of: &[&str]| {
            let row = |path| serde_json::json!({ "worktreePath": path, "repo": "repo" });
            let worktrees: Vec<_> = of.iter().map(row).collect();
            CoordOwnership::from_response(
                serde_json::from_value(serde_json::json!({
                    "sessions": [{
                        "sessionId": "s1",
                        "ownerSessionState": "active",
                        "worktrees": worktrees
                    }]
                }))
                .unwrap(),
            )
        };
        let in_part = |mut ledger: CoordOwnership| {
            ledger.partial = Some("test".to_string());
            ledger
        };
        // A row finds the tree by the spelling of the start, and by the resolved one.
        let (spelled, resolved) = (format!("agent-worktrees/{id}/wt"), format!("{id}/wt"));
        for (ledger, cwd) in [
            (rows(&[&spelled]), root.join(id).join("wt")),
            (rows(&[&resolved]), alias.clone()),
            (in_part(rows(&[&resolved])), alias),
        ] {
            let coord = row_for_dir(&ledger, &cwd);
            assert!(matches!(coord, CoordRowLookup::Matched { .. }), "{cwd:?}");
        }
        // The tree made by hand ends in the same name as an allocated one.
        let ledger = rows(&["wt", "gone"]);
        let read_in_part = in_part(ledger.clone());
        for (ledger, cwd) in [
            (&ledger, &link),
            (&read_in_part, &link),
            (&ledger, &gone),
            (&ledger, &gone.join("")),
            (&read_in_part, &gone),
        ] {
            let coord = row_for_dir(ledger, cwd);
            assert_eq!(
                matches!(coord, CoordRowLookup::Unavailable { .. }),
                ledger.partial.is_some(),
                "{coord:?}"
            );
            let r = finish(
                &cwd.to_string_lossy(),
                &untrusted(),
                Some(&acct),
                Some(&acct),
                coord,
                DialResolution::Override {
                    tier: AutonomyTier::Proceed,
                },
                SpawnSurface::NonInteractive,
            );
            assert!(
                !r.conjuncts.coord_worktree_row.is_satisfied(),
                "{:?}",
                r.conjuncts
            );
            assert!(matches!(
                crate::claude_session::spawn_preconditions::trust_verdict_in(&cfg, &other),
                TrustVerdict::Untrusted { .. }
            ));
        }
    }

    /// The anti-laundering half: a runner-minted entry reads as trusted to the
    /// CLI but is recognisably the runner's, and a pre-existing human grant is
    /// never re-stamped.
    #[test]
    fn runner_minted_trust_is_stamped_and_human_trust_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(workspace_trust::CONFIG_FILE);
        std::fs::write(
            &cfg,
            r#"{"projects":{"/human":{"hasTrustDialogAccepted":true}}}"#,
        )
        .unwrap();
        assert_eq!(
            workspace_trust::ensure_runner_minted_trust_in(&cfg, "/minted"),
            TrustOutcome::Trusted
        );
        assert_eq!(
            workspace_trust::ensure_runner_minted_trust_in(&cfg, "/human"),
            TrustOutcome::AlreadyTrusted
        );
        assert!(workspace_trust::is_runner_minted(&cfg, "/minted"));
        assert!(!workspace_trust::is_runner_minted(&cfg, "/human"));
        assert_eq!(
            crate::claude_session::spawn_preconditions::trust_verdict_in(&cfg, "/minted"),
            TrustVerdict::Trusted
        );
    }

    /// A target that is not a linked worktree IS its own primary checkout.
    #[test]
    fn primary_checkout_is_not_minted_for_a_non_worktree_target() {
        let c = conj(true, false, true);
        let d = decide(&untrusted(), &c, EnforcementPosture::Report);
        assert!(!mints_primary_checkout_trust(
            &d,
            &c,
            EnforcementPosture::Report,
            false
        ));
    }

    #[test]
    fn all_three_conjuncts_grant_at_every_posture() {
        for posture in [
            EnforcementPosture::Report,
            EnforcementPosture::Withhold,
            EnforcementPosture::Block,
        ] {
            let d = decide(&untrusted(), &conj(true, true, true), posture);
            assert!(d.writes_trust(), "{posture:?}");
            assert_eq!(d.rule(), "derived-from-parent-repo-trust");
        }
    }

    /// **The dial flip, in BOTH directions**, which is the phase's gate.
    #[test]
    fn flipping_the_dial_changes_the_outcome_both_ways() {
        let c = conj(true, false, true); // conjunct 2 fails
        let permissive = decide(&untrusted(), &c, EnforcementPosture::Report);
        let strict = decide(&untrusted(), &c, EnforcementPosture::Block);

        assert!(
            permissive.writes_trust() && permissive.allows_spawn(),
            "the permissive setting must preserve the landed behaviour: write, spawn"
        );
        assert!(
            !strict.writes_trust() && !strict.allows_spawn(),
            "the conservative setting must withhold the mint AND refuse the spawn"
        );
        assert_ne!(permissive, strict);
        // …and back: the same conjuncts under the permissive posture again.
        assert_eq!(
            decide(&untrusted(), &c, EnforcementPosture::Report),
            permissive
        );
    }

    #[test]
    fn the_middle_posture_withholds_the_mint_but_still_spawns() {
        let d = decide(
            &untrusted(),
            &conj(true, false, true),
            EnforcementPosture::Withhold,
        );
        assert!(!d.writes_trust());
        assert!(d.allows_spawn());
        assert_eq!(d.label(), "withhold");
    }

    /// Each conjunct must be able to block ALONE — otherwise two of them are
    /// decoration.
    #[test]
    fn each_conjunct_blocks_on_its_own() {
        for (i, c) in [
            conj(false, true, true),
            conj(true, false, true),
            conj(true, true, false),
        ]
        .into_iter()
        .enumerate()
        {
            let d = decide(&untrusted(), &c, EnforcementPosture::Block);
            assert!(
                !d.allows_spawn(),
                "conjunct {i} must be able to block on its own"
            );
            match &d {
                TrustGateDecision::SpawnBlocked { failed, .. } => {
                    assert_eq!(failed.len(), 1, "exactly the one failing conjunct is named")
                }
                other => panic!("expected SpawnBlocked, got {other:?}"),
            }
        }
    }

    /// An UNKNOWN conjunct is not a pass — the whole absence-is-UNKNOWN rule,
    /// asserted at the decision layer rather than only at the probes.
    #[test]
    fn an_unknown_conjunct_is_not_a_pass() {
        let c = Conjuncts {
            coord_worktree_row: ConjunctVerdict::Unknown {
                reason: "coord unreachable and shape undetermined".to_string(),
            },
            parent_repo_trusted: ConjunctVerdict::Satisfied {
                decided_by: "test",
                detail: String::new(),
            },
            config_dir_pinned: ConjunctVerdict::Satisfied {
                decided_by: "test",
                detail: String::new(),
            },
        };
        assert!(!c.all_satisfied());
        assert_eq!(c.failing().len(), 1);
        assert!(!decide(&untrusted(), &c, EnforcementPosture::Block).allows_spawn());
    }

    #[test]
    fn only_a_block_on_an_unread_dial_is_marked_unread() {
        let block = || {
            decide(
                &untrusted(),
                &conj(true, false, true),
                EnforcementPosture::Block,
            )
        };
        let unread = DialResolution::Unresolved {
            error: "transport: reset; retry — later".to_string(),
        };
        let r = annotate_unread_dial(block(), &unread)
            .refusal()
            .expect("still a block");
        assert!(refusal_rests_on_unread_dial(&r), "{r}");
        assert!(r.contains("transport: reset; retry — later"), "{r}");
        // A block on a dial that WAS read stays unmarked.
        for dial in [
            DialResolution::Absent,
            DialResolution::Fresh {
                tier: AutonomyTier::AskFirst,
            },
        ] {
            let r = annotate_unread_dial(block(), &dial).refusal().unwrap();
            assert!(!refusal_rests_on_unread_dial(&r), "{dial:?}: {r}");
        }
        // A non-block decision is never changed, and carries no refusal.
        let grant = TrustGateDecision::Grant {
            rule: "dial-permits-underived-mint",
        };
        assert_eq!(annotate_unread_dial(grant.clone(), &unread), grant);
        // A string that is not a trust-gate refusal is never read as one.
        assert!(!refusal_rests_on_unread_dial(DIAL_UNREAD_REFUSAL_MARKER));
    }

    #[test]
    fn a_blocked_spawn_carries_a_typed_refusal_naming_the_conjunct() {
        let d = decide(
            &untrusted(),
            &conj(true, false, true),
            EnforcementPosture::Block,
        );
        let r = d.refusal().expect("a block must carry a refusal");
        assert!(r.starts_with("spawn_blocked ("), "{r}");
        assert!(r.contains("parent_repo_trusted"), "{r}");
        assert!(decide(
            &untrusted(),
            &conj(true, true, true),
            EnforcementPosture::Block
        )
        .refusal()
        .is_none());
    }

    #[test]
    fn the_derivation_line_names_every_conjunct_and_how_it_was_decided() {
        let line = conj(true, false, true).derivation();
        for name in [
            "coord_worktree_row=satisfied",
            "parent_repo_trusted=failed",
            "config_dir_pinned=satisfied",
        ] {
            assert!(line.contains(name), "{line}");
        }
        assert!(line.contains("by test"), "{line}");
    }

    /// The field-observed shape: an entry that EXISTS with the flag explicitly
    /// `false`. It must reach the gate as untrusted, not as trusted.
    #[test]
    fn the_field_observed_explicit_false_shape_reaches_the_gate_as_untrusted() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(workspace_trust::CONFIG_FILE);
        std::fs::write(
            &file,
            r#"{"projects":{"D:/w/repo":{"hasTrustDialogAccepted":false,"allowedTools":[]}}}"#,
        )
        .unwrap();
        let v = super::super::spawn_preconditions::trust_verdict_in(&file, "D:/w/repo");
        assert_eq!(
            v,
            TrustVerdict::Untrusted {
                reason: "hasTrustDialogAccepted is explicitly false"
            }
        );
        // …and the parent conjunct built from that same read fails rather than
        // passing, which is the arm that stops trust being minted for a repo a
        // human explicitly declined.
        let parent = decide_parent_conjunct(Some(tmp.path()), |k| {
            super::super::spawn_preconditions::trust_verdict_in(&file, k)
        });
        assert_eq!(parent.label(), "failed");
        assert!(!decide(&v, &conj(true, false, true), EnforcementPosture::Block).allows_spawn());
    }

    // ------------------------------------------------- the string-typed seam

    /// The PTY seam hands a refusal back as text. The prefix classifier must
    /// recognise exactly what `refusal()` renders and nothing else — a create
    /// failure or a resource-guard refusal carrying the word elsewhere is not a
    /// block.
    #[test]
    fn a_rendered_refusal_is_recognised_by_its_prefix_and_nothing_else_is() {
        let r = decide(
            &untrusted(),
            &conj(false, true, true),
            EnforcementPosture::Block,
        )
        .refusal()
        .unwrap();
        assert!(is_spawn_blocked_refusal(&r), "{r}");
        assert!(r.starts_with(SPAWN_BLOCKED_REFUSAL_PREFIX));
        for other in [
            "terminal session create failed: spawn_blocked (…)",
            "resource_guard:critical:free_commit_bytes: commit headroom below the floor",
            "",
            "SPAWN_BLOCKED",
        ] {
            assert!(!is_spawn_blocked_refusal(other), "{other:?}");
        }
    }

    /// The account-resolved sync door: a target that already reads trusted for
    /// the pinned account mints nothing and refuses nothing at ANY dial
    /// position — the same short-circuit the async door has, reached through
    /// the one helper every blocking surface now shares.
    #[test]
    fn the_account_sync_door_short_circuits_on_an_already_trusted_target() {
        let account = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let key = workspace_trust::project_key(target.path()).unwrap();
        std::fs::write(
            account.path().join(workspace_trust::CONFIG_FILE),
            serde_json::json!({ "projects": { key: { "hasTrustDialogAccepted": true } } })
                .to_string(),
        )
        .unwrap();
        // The strictest dial the override can express; it must not matter.
        let _env_lock = crate::test_env::env_lock();
        let _restore = crate::test_env::EnvVarRestore::capture(&[DIAL_OVERRIDE_ENV]);
        std::env::set_var(DIAL_OVERRIDE_ENV, "ask-first");
        let report = pre_accept_for_account_sync(
            &target.path().to_string_lossy(),
            Some(&account.path().to_string_lossy()),
            SpawnSurface::InteractivePty,
        );
        assert_eq!(report.trust, TrustVerdict::Trusted);
        assert_eq!(report.decision, TrustGateDecision::AlreadyTrusted);
        assert!(report.decision.refusal().is_none());
        assert!(report.write_outcome.is_none(), "nothing may be minted");
        // The verdict was computed against the PINNED account's file, and
        // conjunct 3 sees the same file on both sides.
        assert_eq!(
            report.account_config_file.as_deref(),
            Some(
                account
                    .path()
                    .join(workspace_trust::CONFIG_FILE)
                    .to_string_lossy()
                    .as_ref()
            )
        );
    }

    /// …and an UNTRUSTED target under the strictest dial refuses through that
    /// same door, with the refusal in the prefix-classifiable form the PTY seam
    /// relies on.
    #[test]
    fn the_account_sync_door_refuses_an_underivable_mint_at_ask_first() {
        let account = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        std::fs::write(
            account.path().join(workspace_trust::CONFIG_FILE),
            r#"{"projects":{}}"#,
        )
        .unwrap();
        let _env_lock = crate::test_env::env_lock();
        let _restore = crate::test_env::EnvVarRestore::capture(&[DIAL_OVERRIDE_ENV]);
        std::env::set_var(DIAL_OVERRIDE_ENV, "ask-first");
        let report = pre_accept_for_account_sync(
            &target.path().to_string_lossy(),
            Some(&account.path().to_string_lossy()),
            SpawnSurface::NonInteractive,
        );
        assert!(matches!(report.trust, TrustVerdict::Untrusted { .. }));
        assert_eq!(report.posture, EnforcementPosture::Block);
        let refusal = report.decision.refusal().expect("ask-first must block");
        assert!(is_spawn_blocked_refusal(&refusal), "{refusal}");
        assert!(report.write_outcome.is_none(), "a block never writes");
        // A plain temp dir is not a linked worktree: conjunct 1 failed on the
        // local arm, and the refusal says so.
        assert!(refusal.contains("coord_worktree_row=failed"), "{refusal}");
    }

    // ------------------------------------------------------- surface promotion

    /// A withheld mint is a degradation for a `--print` child and a HANG for a
    /// PTY child. Exactly one arm of the matrix moves: Withhold on the PTY
    /// becomes a block under its own rule, keeping the failing conjuncts; every
    /// other decision is untouched on both surfaces.
    #[test]
    fn only_withhold_on_an_interactive_pty_is_promoted_and_it_keeps_its_conjuncts() {
        let withheld = decide(
            &untrusted(),
            &conj(true, false, true),
            EnforcementPosture::Withhold,
        );
        let TrustGateDecision::Withhold { failed, .. } = &withheld else {
            panic!("fixture must withhold: {withheld:?}");
        };
        let failed = failed.clone();

        let promoted = promote_for_surface(withheld.clone(), SpawnSurface::InteractivePty);
        assert_eq!(
            promoted,
            TrustGateDecision::SpawnBlocked {
                rule: RULE_WITHHOLD_ON_INTERACTIVE_PTY,
                failed,
            }
        );
        let refusal = promoted.refusal().expect("a promoted withhold refuses");
        assert!(is_spawn_blocked_refusal(&refusal), "{refusal}");
        assert!(refusal.contains("parent_repo_trusted"), "{refusal}");
        // The `--print` surface keeps the withhold: the spawn proceeds, degraded.
        assert_eq!(
            promote_for_surface(withheld.clone(), SpawnSurface::NonInteractive),
            withheld
        );

        for surface in [SpawnSurface::NonInteractive, SpawnSurface::InteractivePty] {
            for (trust, posture) in [
                (TrustVerdict::Trusted, EnforcementPosture::Withhold),
                (untrusted(), EnforcementPosture::Report),
                (untrusted(), EnforcementPosture::Block),
            ] {
                let d = decide(&trust, &conj(true, false, true), posture);
                assert_eq!(
                    promote_for_surface(d.clone(), surface),
                    d,
                    "{surface:?} {d:?}"
                );
            }
            let granted = decide(
                &untrusted(),
                &conj(true, true, true),
                EnforcementPosture::Block,
            );
            assert_eq!(promote_for_surface(granted.clone(), surface), granted);
        }
    }

    /// The account door threads the surface through to the decision: the same
    /// dial and the same target refuse on a PTY and merely withhold for a
    /// `--print` child.
    #[test]
    fn the_account_sync_door_refuses_a_withheld_mint_only_on_a_pty() {
        let account = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        std::fs::write(
            account.path().join(workspace_trust::CONFIG_FILE),
            r#"{"projects":{}}"#,
        )
        .unwrap();
        let _env_lock = crate::test_env::env_lock();
        let _restore = crate::test_env::EnvVarRestore::capture(&[DIAL_OVERRIDE_ENV]);
        std::env::set_var(DIAL_OVERRIDE_ENV, "draft-required");
        let cwd = target.path().to_string_lossy().into_owned();
        let acct = account.path().to_string_lossy().into_owned();

        let print_child =
            pre_accept_for_account_sync(&cwd, Some(&acct), SpawnSurface::NonInteractive);
        assert_eq!(print_child.posture, EnforcementPosture::Withhold);
        assert!(matches!(
            print_child.decision,
            TrustGateDecision::Withhold { .. }
        ));
        assert!(print_child.decision.refusal().is_none());
        assert!(print_child.write_outcome.is_none());

        let pty_child =
            pre_accept_for_account_sync(&cwd, Some(&acct), SpawnSurface::InteractivePty);
        assert_eq!(
            pty_child.posture,
            EnforcementPosture::Withhold,
            "the dial is unchanged"
        );
        assert_eq!(pty_child.surface, SpawnSurface::InteractivePty);
        let refusal = pty_child
            .decision
            .refusal()
            .expect("a PTY child must not be left to hang");
        assert!(
            refusal.contains(RULE_WITHHOLD_ON_INTERACTIVE_PTY),
            "{refusal}"
        );
        assert!(pty_child.write_outcome.is_none(), "still nothing minted");
    }

    #[test]
    fn an_interactive_grant_that_did_not_land_is_refused_spawn_blocked() {
        // D6: a granted trust write that left the flag untrusted must not start
        // a PTY child that can only hang on the dialog.
        let grant = TrustGateDecision::Grant {
            rule: "derived-from-parent-repo",
        };
        for why in ["Skipped(\"no-projects-map\")", "Failed(\"disk full\")"] {
            let landing: Result<(), String> = Err(why.to_string());
            let d =
                promote_unlanded_grant(grant.clone(), SpawnSurface::InteractivePty, Some(&landing));
            assert_eq!(
                d.rule(),
                RULE_GRANT_DID_NOT_LAND_ON_INTERACTIVE_PTY,
                "{why}"
            );
            assert!(!d.allows_spawn(), "{why}");
            let refusal = d.refusal().expect("a block always renders a refusal");
            assert!(is_spawn_blocked_refusal(&refusal), "{refusal}");
            assert!(refusal.contains("did not land"), "{refusal}");
            assert!(
                refusal.contains(why),
                "the refusal names the write outcome: {refusal}"
            );
        }
    }

    #[test]
    fn a_landed_or_absent_grant_and_a_print_child_are_left_alone() {
        let grant = TrustGateDecision::Grant {
            rule: "derived-from-parent-repo",
        };
        let landed: Result<(), String> = Ok(());
        let failed: Result<(), String> = Err("Failed(\"x\")".to_string());
        // The grant landed: spawn as before.
        assert_eq!(
            promote_unlanded_grant(grant.clone(), SpawnSurface::InteractivePty, Some(&landed)),
            grant
        );
        // A `--print` child degrades instead of hanging, so it is not blocked.
        assert_eq!(
            promote_unlanded_grant(grant.clone(), SpawnSurface::NonInteractive, Some(&failed)),
            grant
        );
        // Nothing to promote when no grant was attempted, whatever the decision.
        for d in [
            TrustGateDecision::AlreadyTrusted,
            TrustGateDecision::Withhold {
                rule: "w",
                failed: vec![],
            },
            TrustGateDecision::SpawnBlocked {
                rule: "b",
                failed: vec![],
            },
        ] {
            assert_eq!(
                promote_unlanded_grant(d.clone(), SpawnSurface::InteractivePty, None),
                d
            );
            assert_eq!(
                promote_unlanded_grant(d.clone(), SpawnSurface::InteractivePty, Some(&failed)),
                d,
                "only a Grant is promoted"
            );
        }
    }
}
