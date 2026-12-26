//! On-demand agent-worktree reclaim (plan
//! `2026-07-19-worktree-cleanup-lifecycle-tracking`, Phase 4 — the EXECUTE +
//! TRIGGER halves).
//!
//! ## The through-line
//!
//! **coord DECIDES → the runner EXECUTES → a human button or an agent
//! TRIGGERS.** coord owns reap eligibility (its five numbered gates G1–G5 plus
//! the Phase-2 retention pin); the runner owns the disk and the WIP-safe
//! removal path; this module is the *consented, visible* trigger in front of
//! it.
//!
//! ## Why this exists when a reclaim poller already runs
//!
//! [`super::reclaim::spawn_reclaim`] is invoked UNCONDITIONALLY at boot
//! (`main.rs`) and polls coord every 300s on every runner today. What is
//! default-OFF is coord's **willingness to emit an armed `remove`**
//! (coord-side `COORD_WORKTREE_RECLAIM_ENABLED`). So the accurate framing is:
//! *the executor already runs silently everywhere; it is simply never handed
//! anything destructive to do.* That silent path has **no visibility and no
//! per-item consent**, which is exactly why it is kept disarmed.
//!
//! This module adds the opposite posture — the operator (or an agent acting
//! for them) SEES the exact set that would be removed, with a reason for every
//! refusal, and then presses a button. It therefore does NOT require arming
//! the silent path, and must never be used to arm it.
//!
//! ## Guard layering (two independent layers, both kept)
//!
//! | Guard | Owner | Fact | `reason` |
//! |---|---|---|---|
//! | **G1** dirty | coord (inviolable) **+** runner re-check | uncommitted WIP | `dirty` |
//! | **G2** not landed | coord | HEAD not on the repo's trunk, PR unmerged | `not-landed` |
//! | **G3** session-live | coord | another live claim/session on the path | `session-live` |
//! | **G4** main-merge | coord | active `MainMerge` claim on the repo | `main-merge` |
//! | **G5** grace | coord | per-signal grace not elapsed | `grace` |
//! | pin | coord (Phase 2) | `retention='pinned'` | `pinned` |
//! | **G6** in-flight build | **runner only** | held `.cargo-lock` / recent activity | `building` |
//!
//! G6 is runner-local disk truth coord cannot see, so coord's cleared set
//! deliberately excludes it — this module applies it and returns the item in
//! `skipped[]`. The runner NEVER trusts coord's dirty verdict alone: it
//! re-runs `git status --porcelain` at execution time
//! ([`super::reclaim::worktree_is_dirty`]) and `plan_reclaim`'s own
//! "Defense in depth #1" `is_dirty` check still fires inside the plan.
//!
//! **Every refusal carries a specific reason — never a silent drop.**

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;

use super::canonical_paths::default_canonical_path;
use super::census::{self, CensusSnapshot, WorktreeCensus};
use super::custody::{
    self, coord::CoordOwnership, Attribution, AttributionInput, CoordOwner, CustodyRecord,
    SessionDirectory,
};
use super::reclaim::{self, ReclaimAction, ReclaimInstruction, ReclaimPull, ReclaimStep};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

// ---------------------------------------------------------------------------
// Bounded-wait policy — the endpoint must ALWAYS answer.
// ---------------------------------------------------------------------------

/// How long the survey will wait for a census snapshot before answering
/// anyway. Small on purpose: a census WALK takes minutes on a real machine, so
/// waiting for one is never the plan — this only smooths the case where a walk
/// is about to finish.
const DEFAULT_CENSUS_WAIT_SECS: u64 = 2;

/// Hard ceiling on the caller-supplied `?waitSecs=`. The endpoint answers
/// within this plus coord's own bounded (15s) pull, no matter what.
const MAX_CENSUS_WAIT_SECS: u64 = 10;

/// A snapshot older than this is labelled `stale` rather than `fresh`. Twice
/// the 300s census cadence, so a single missed tick does not cry wolf.
const CENSUS_STALE_AFTER_SECS: u64 = 600;

/// A last-good coord pull older than this is ABSENT, never "reachable": the
/// survey then makes a live pull instead. Twice the reclaim poller's 300 s
/// cadence (`reclaim::DEFAULT_RECLAIM_INTERVAL_SECS`), so one missed or slow
/// poller tick does not drop the snapshot, and two do.
const COORD_PULL_STALE_AFTER_SECS: u64 = 600;

// ---------------------------------------------------------------------------
// Where the survey's coord half comes from.
// ---------------------------------------------------------------------------

/// How [`survey`] gets coord's decision.
///
/// Plan `2026-11-28-reclaimable-survey-serves-the-reclaim-pollers-last-good-coord-pull`:
/// a live pull per GET under a fixed 15 s timeout blinded every class-2 pass
/// whenever coord was slower than that, while the poller held a good pull the
/// whole time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullPolicy {
    /// Use the last-good pull when it is in bound (≤
    /// [`COORD_PULL_STALE_AFTER_SECS`] old, same device and coord base) and
    /// make NO coord request; otherwise pull live. For READ-ONLY callers.
    SnapshotFirst,
    /// Always pull live. For a caller whose coord half AUTHORIZES a removal
    /// (`reclaim_now`): a decision up to 10 minutes old must never do that.
    LiveOnly,
}

/// Which pull the survey's coord half rests on. Serialized as
/// `"live"` | `"poller_snapshot"` | `"on_demand_snapshot"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PullSource {
    /// A pull made for this very request.
    Live,
    /// The background reclaim poller's last-good pull, reused.
    PollerSnapshot,
    /// An earlier on-demand (survey) pull, reused.
    OnDemandSnapshot,
}

impl PullSource {
    fn of_snapshot(taker: reclaim::PullTaker) -> Self {
        match taker {
            reclaim::PullTaker::Poller => PullSource::PollerSnapshot,
            reclaim::PullTaker::OnDemand => PullSource::OnDemandSnapshot,
        }
    }
}

/// Where a coord pull came from, when coord answered it, and how old it was
/// when the survey SELECTED it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullProvenance {
    pub source: PullSource,
    pub taken_at: chrono::DateTime<chrono::Utc>,
    /// Age in seconds at selection — `0` for a live pull. Measured where the
    /// age bound is checked ([`choose_pull`]), never again after the survey's
    /// census wait and ownership walk: a snapshot admitted at the bound must
    /// not be REPORTED past it, or a consumer that trusts only age ≤ 600
    /// reads an admitted decision as over-age.
    pub age_secs: u64,
}

impl PullProvenance {
    /// A pull made for this request; `taken_at` is what [`reclaim::fetch_pull`]
    /// recorded.
    fn live(taken_at: chrono::DateTime<chrono::Utc>) -> Self {
        PullProvenance {
            source: PullSource::Live,
            taken_at,
            age_secs: 0,
        }
    }

    /// A reused last-good pull, aged as [`choose_pull`] measured it.
    fn of_snapshot(snap: &reclaim::LastGoodPull, age_secs: u64) -> Self {
        PullProvenance {
            source: PullSource::of_snapshot(snap.taker),
            taken_at: snap.taken_at,
            age_secs,
        }
    }
}

/// What [`choose_pull`] decided.
#[derive(Debug, Clone)]
enum PullChoice {
    /// Serve this in-bound last-good pull; make no coord request. `age_secs`
    /// is its age at selection, in `0..=COORD_PULL_STALE_AFTER_SECS`.
    Snapshot {
        snap: reclaim::LastGoodPull,
        age_secs: u64,
    },
    /// Make a live pull.
    Live,
}

/// PURE selector of the survey's coord half. `current` is the
/// `(device_id, coord_base)` this runner would pull from right now; `None`
/// (unconfigured) never matches a snapshot. A snapshot is used only under
/// [`PullPolicy::SnapshotFirst`], when its key matches `current`, and when
/// its exact age is in `0..=COORD_PULL_STALE_AFTER_SECS` seconds — a
/// `taken_at` in the future (a wall clock that stepped back), by any amount,
/// is not trusted either.
fn choose_pull(
    policy: PullPolicy,
    snapshot: Option<reclaim::LastGoodPull>,
    current: Option<(Uuid, &str)>,
    now: chrono::DateTime<chrono::Utc>,
) -> PullChoice {
    if policy == PullPolicy::LiveOnly {
        return PullChoice::Live;
    }
    let (Some(snap), Some((device_id, base))) = (snapshot, current) else {
        return PullChoice::Live;
    };
    if snap.device_id != device_id || snap.coord_base != base {
        return PullChoice::Live;
    }
    // Any future `taken_at` is refused outright, by any amount.
    if snap.taken_at > now {
        return PullChoice::Live;
    }
    // The bound compares the exact `TimeDelta`: truncating to whole seconds
    // (or milliseconds) first would admit an age just past 600 s.
    let age = now - snap.taken_at;
    if age > chrono::Duration::seconds(COORD_PULL_STALE_AFTER_SECS as i64) {
        return PullChoice::Live;
    }
    // Reported in whole seconds, truncated; `age <= 600 s` keeps it `<= 600`.
    PullChoice::Snapshot {
        snap,
        age_secs: age.num_seconds().max(0) as u64,
    }
}

// ---------------------------------------------------------------------------
// Skip reasons — the refusal vocabulary. One token per guard.
// ---------------------------------------------------------------------------

/// Why an item was NOT reclaimed. Serialized kebab-case; every `skipped[]`
/// entry carries exactly one, so a refusal is never silent or unexplained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkipReason {
    /// **G1** — uncommitted work in the tree. Inviolable, checked BOTH by
    /// coord's census verdict and by the runner's own execution-time
    /// `git status --porcelain`.
    Dirty,
    /// **G1, on a tree nobody could read.** `git status --porcelain` did not
    /// answer (timed out, failed to spawn, or exited non-zero against a
    /// `.git` that is present or undeterminable — [`super::dirty::DirtyVerdict::Unknown`]),
    /// so [`CandidateFacts::is_dirty`] is `true` only because "not provably
    /// clean" fails closed.
    ///
    /// The GATE outcome is identical to [`SkipReason::Dirty`] — both refuse,
    /// which is the whole point of the fail-closed bool. The DESCRIPTION is
    /// not: `Dirty`'s detail tells the operator to "commit or stash it first",
    /// and for a tree on a dead mount or behind a wedged git that is an
    /// instruction which fails for exactly the reason the probe did. This
    /// reason exists so the panel says what actually happened.
    DirtinessUnknown,
    /// Phase-2 `retention='pinned'` — kept for follow-up work.
    Pinned,
    /// **G3** — another live session/claim references this path.
    SessionLive,
    /// **G6** — a build is in flight (runner-local: held `.cargo-lock`, or
    /// `target`/`node_modules`/root touched inside the activity window).
    Building,
    /// **G2** — the work has not landed on the repo's trunk (and no merged
    /// PR). The trunk is whatever `census::compute_landed_in_main` resolved
    /// for that repo, which is not necessarily `main`.
    NotLanded,
    /// **G4** — an active `MainMerge` claim is mid-op on this repo.
    MainMerge,
    /// **G5** — the per-signal reclaim grace has not elapsed yet.
    Grace,
    /// coord has no trigger signal for this worktree — it is simply still in
    /// use / not a reclaim candidate.
    NotACandidate,
    /// coord's latest census row for this path is older than its per-row
    /// freshness bound (`DeferReason::StaleCensus`), so every census-derived
    /// gate fact is untrustworthy and coord defers BOTH actions until a fresh
    /// census tick re-observes the path. Resolves on its own with the next
    /// census publish — a statement about coord's data, not about the tree.
    StaleCensus,
    /// coord's trigger for this path is `undeclared`
    /// (`DeferReason::UndeclaredNotRemovable`): no `coord.agent_worktrees`
    /// row, so removal authority is WITHDRAWN outright — not a gate that has
    /// yet to clear. Unlike [`SkipReason::NotLanded`]/[`SkipReason::Grace`]
    /// this never resolves with time; only allocating the tree through
    /// coord makes it drainable by policy.
    UndeclaredNotRemovable,
    /// coord's trigger for this path is `landed_idle`
    /// (`DeferReason::LandedIdleNotRemovable`, plan
    /// `2026-09-17-coord-worktree-nomination-is-event-only-so-landed-clean-unowned-trees-hold-slots-forever`
    /// Phase 3): landed, clean and idle past the retention clock, which earns
    /// at most a non-destructive rejunction. Removal is deliberately NOT
    /// authorized for that signal, so this does not resolve with time either.
    LandedIdleNotRemovable,
    /// coord did not clear this worktree and gave no typed reason — a coord
    /// that serves no `blocked` list (every coord before plan
    /// `2026-09-17-coord-worktree-nomination-is-event-only-so-landed-clean-unowned-trees-hold-slots-forever`
    /// Phase 4), a path coord never evaluated, or a token this build does not
    /// know. Honest UNKNOWN, not a claim that it is safe.
    NotCleared,
    /// coord is unreachable — with no decision there is no eligibility.
    /// Fail-safe: nothing is reclaimable while this holds.
    CoordUnreachable,
    /// The path vanished from disk between the survey and the execution.
    Absent,
    /// The caller named an id that is not in the current reapable set.
    NotReapable,
    /// Another checkout of the SAME allocation (a sibling under the agent's
    /// `<worktree-root>/<agent-uuid>/` dir) is dirty, unreadable or building
    /// right now — [`reclaim::busy_allocation_sibling`]. Runner-local and
    /// execution-time only: the survey never carries it, because only the live
    /// re-check probes the siblings.
    SiblingBusy,
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            SkipReason::Dirty => "dirty",
            SkipReason::DirtinessUnknown => "dirtiness-unknown",
            SkipReason::Pinned => "pinned",
            SkipReason::SessionLive => "session-live",
            SkipReason::Building => "building",
            SkipReason::NotLanded => "not-landed",
            SkipReason::MainMerge => "main-merge",
            SkipReason::Grace => "grace",
            SkipReason::NotACandidate => "not-a-candidate",
            SkipReason::StaleCensus => "stale-census",
            SkipReason::UndeclaredNotRemovable => "undeclared-not-removable",
            SkipReason::LandedIdleNotRemovable => "landed-idle-not-removable",
            SkipReason::NotCleared => "not-cleared",
            SkipReason::CoordUnreachable => "coord-unreachable",
            SkipReason::Absent => "absent",
            SkipReason::NotReapable => "not-reapable",
            SkipReason::SiblingBusy => "sibling-busy",
        }
    }

    /// A one-sentence operator-facing explanation. This is what the UI panel
    /// renders under each blocked row — the "you see exactly why" half of the
    /// consent story.
    pub fn detail(self) -> &'static str {
        match self {
            SkipReason::Dirty => "Uncommitted work in this tree (G1) — commit or stash it first.",
            SkipReason::DirtinessUnknown => {
                "Dirtiness could NOT be measured — `git status` did not answer here (G1 fails \
                 closed). This is not a claim that the tree holds work: inspect the path \
                 (dead mount, permissions, wedged git) — committing will fail the same way."
            }
            SkipReason::Pinned => {
                "Pinned for follow-up work (retention='pinned') — unpin to reclaim."
            }
            SkipReason::SessionLive => {
                "Another live session or claim still references this path (G3)."
            }
            SkipReason::Building => {
                "A build is in flight here (G6) — cargo lock held or recent activity."
            }
            SkipReason::NotLanded => "The work has not landed on the repo's trunk yet (G2).",
            SkipReason::MainMerge => "A main-merge is mid-flight on this repo (G4).",
            SkipReason::Grace => "Still inside the reclaim grace window (G5).",
            SkipReason::NotACandidate => {
                "Not a reclaim candidate — coord has no trigger signal for it."
            }
            SkipReason::StaleCensus => {
                "coord's census of this path is out of date, so it will not judge it — \
                 wait for the next census publish to re-observe it."
            }
            SkipReason::UndeclaredNotRemovable => {
                "coord has no allocation record for this worktree, so it can never \
                 authorize removing it — this does not clear with time. Allocate it \
                 through coord to make it drainable by policy."
            }
            SkipReason::LandedIdleNotRemovable => {
                "Landed, clean and idle — coord offers only a non-destructive rejunction \
                 for that and never authorizes removing it on that signal alone."
            }
            SkipReason::NotCleared => {
                "coord has not cleared this worktree for removal and gave no reason for it."
            }
            SkipReason::CoordUnreachable => {
                "coord is unreachable — nothing can be reclaimed without its decision."
            }
            SkipReason::Absent => "No longer present on disk.",
            SkipReason::NotReapable => "Not in the reapable set at execution time.",
            SkipReason::SiblingBusy => {
                "Another checkout of this allocation is dirty, unreadable or building — \
                 the removal waits until every sibling is clean and idle."
            }
        }
    }

    /// Map coord's per-path defer token onto our vocabulary, through
    /// [`KNOWN_COORD_DEFER_TOKENS`] — the one table, so the mapping and the
    /// list coord's pairing test mirrors cannot drift apart.
    ///
    /// Only a token outside that table degrades to [`SkipReason::NotCleared`]
    /// (honest unknown) rather than being dropped. That fallback exists for
    /// version skew — a coord newer than this build — never for a token coord
    /// is known to emit.
    fn from_coord_token(token: &str) -> SkipReason {
        KNOWN_COORD_DEFER_TOKENS
            .iter()
            .find(|(t, _)| *t == token)
            .map_or(SkipReason::NotCleared, |&(_, reason)| reason)
    }
}

/// Every per-path defer token coord can put in the reclaim pull's `blocked`
/// list. coord serves that list from plan
/// `2026-09-17-coord-worktree-nomination-is-event-only-so-landed-clean-unowned-trees-hold-slots-forever`
/// Phase 4 onward (a coord before it sends none, and every deferred path
/// renders [`SkipReason::NotCleared`]); that phase's coord half adds the
/// pairing test `every_defer_reason_maps_to_a_named_skip_reason`, which
/// mirrors this table. `blocked.reason` is always a `DeferReason::as_str`
/// token — the reason REMOVAL was refused. Rows, in order:
///
/// - the nine `DeferReason::as_str` tokens of coord's `DeferReason::ALL` as of
///   2026-09-30 (`dirty` … `undeclared_not_removable`);
/// - `landed_idle_not_removable` — `DeferReason::LandedIdleNotRemovable`, added
///   by Phase 3 of plan
///   `2026-09-17-coord-worktree-nomination-is-event-only-so-landed-clean-unowned-trees-hold-slots-forever`;
///
/// coord's `sinkless_rejunction` metrics label is deliberately absent: it
/// describes a withheld REJUNCTION, not why removal was refused, so it can
/// never be the reason a `blocked` entry carries.
///
/// Device-grain labels (`census_load_failed`, …) are deliberately absent: they
/// are not about a path, so they can never key a `blocked` entry. A new coord
/// token needs a row here with its own NAMED [`SkipReason`] — mapping it to
/// [`SkipReason::NotCleared`] is refused by
/// `every_known_coord_defer_token_maps_to_a_named_arm`.
pub const KNOWN_COORD_DEFER_TOKENS: &[(&str, SkipReason)] = &[
    ("dirty", SkipReason::Dirty),
    ("not_landed", SkipReason::NotLanded),
    ("other_live_reference", SkipReason::SessionLive),
    ("serialize_claim_active", SkipReason::MainMerge),
    ("grace_pending", SkipReason::Grace),
    ("not_a_candidate", SkipReason::NotACandidate),
    ("pinned", SkipReason::Pinned),
    ("stale_census", SkipReason::StaleCensus),
    (
        "undeclared_not_removable",
        SkipReason::UndeclaredNotRemovable,
    ),
    (
        "landed_idle_not_removable",
        SkipReason::LandedIdleNotRemovable,
    ),
];

// ---------------------------------------------------------------------------
// The pure guard — the load-bearing decision.
// ---------------------------------------------------------------------------

/// Every fact needed to decide ONE worktree, pre-resolved by the caller.
/// PURE input: no DB, no disk, no clock — so the guard is exhaustively
/// unit-testable (mirrors coord's own `CandidateInput`/`gate` shape).
#[derive(Debug, Clone)]
pub struct CandidateFacts {
    /// coord emitted an `action: "remove"` instruction for this path — i.e.
    /// its G1–G5 (+ Phase-2 pin) gate CLEARED it.
    pub coord_reapable: bool,
    /// coord's typed reason when it did NOT clear the path.
    pub coord_block_reason: Option<SkipReason>,
    /// G1 — dirty per the census AND/OR the runner's own `git status`.
    pub is_dirty: bool,
    /// Whether [`Self::is_dirty`] is a MEASUREMENT or the fail-closed default
    /// an unreadable tree gets (`census::WorktreeCensus::is_dirty_known`).
    ///
    /// [`classify`] refuses either way — G1 is inviolable — but it refuses
    /// under [`SkipReason::DirtinessUnknown`] rather than [`SkipReason::Dirty`]
    /// when this is `false`, because the two need different operator action
    /// and only one of them is a statement about uncommitted work.
    pub is_dirty_known: bool,
    /// Phase-2 retention pin.
    pub pinned: bool,
    /// G3 — another live session/claim on the path.
    pub session_live: bool,
    /// G6 — runner-local in-flight build.
    pub building: bool,
    /// The worktree root exists on disk right now.
    pub root_exists: bool,
    /// coord could not be reached — no decision, therefore no eligibility.
    pub coord_unreachable: bool,
}

/// Hand-written rather than derived, for ONE field: `is_dirty_known` must
/// default to `true` ("measured"), not to `bool::default()`. A derived
/// `Default` would make every `..Default::default()` construction assert that
/// its dirtiness was never measured, which is the loudest possible refusal
/// (and a fabrication in the other direction). The default facts describe a
/// clean, measured, idle tree.
impl Default for CandidateFacts {
    fn default() -> Self {
        Self {
            coord_reapable: false,
            coord_block_reason: None,
            is_dirty: false,
            is_dirty_known: true,
            pinned: false,
            session_live: false,
            building: false,
            root_exists: false,
            coord_unreachable: false,
        }
    }
}

/// The verdict for one worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Safe to remove on demand.
    Reap,
    /// Refused, with the specific reason.
    Skip(SkipReason),
}

/// The guard. Order is the safety contract and is deliberately
/// **runner-guards-first**: the runner's own disk truth (absent / dirty /
/// pinned / session-live / building) can refuse an item coord cleared, but
/// coord's clearance can NEVER override a runner refusal. Only when every
/// local guard passes AND coord cleared the path do we return
/// [`Decision::Reap`].
pub fn classify(f: &CandidateFacts) -> Decision {
    if !f.root_exists {
        return Decision::Skip(SkipReason::Absent);
    }
    // G1 — inviolable, first, always. Split in two by whether the dirtiness
    // was MEASURED: identical refusal, different sentence. The unmeasured arm
    // is checked FIRST and independently of `is_dirty`, so a producer that
    // ever publishes `is_dirty_known: false` alongside a `false` bool still
    // fails closed instead of being reaped.
    if !f.is_dirty_known {
        return Decision::Skip(SkipReason::DirtinessUnknown);
    }
    if f.is_dirty {
        return Decision::Skip(SkipReason::Dirty);
    }
    // Phase-2 pin — an explicit keep-for-follow-up intent outranks candidacy.
    if f.pinned {
        return Decision::Skip(SkipReason::Pinned);
    }
    // G3 — someone else is still on it.
    if f.session_live {
        return Decision::Skip(SkipReason::SessionLive);
    }
    // G6 — runner-only; coord's cleared set cannot account for it.
    if f.building {
        return Decision::Skip(SkipReason::Building);
    }
    if f.coord_unreachable {
        return Decision::Skip(SkipReason::CoordUnreachable);
    }
    if f.coord_reapable {
        return Decision::Reap;
    }
    Decision::Skip(f.coord_block_reason.unwrap_or(SkipReason::NotCleared))
}

// ---------------------------------------------------------------------------
// Wire types — `GET /agent-worktrees/reclaimable`.
// ---------------------------------------------------------------------------

/// One surveyed worktree as the panel / agent sees it.
#[derive(Debug, Clone, Serialize)]
pub struct SurveyItem {
    /// Stable handle used by `POST /agent-worktrees/reclaim {ids}` — the
    /// normalized worktree path (lowercased, forward slashes).
    pub id: String,
    /// The path as it appears on disk.
    pub worktree_path: String,
    pub repo: String,
    pub branch: Option<String>,
    /// `"reapable"` | `"blocked"`.
    pub status: &'static str,
    /// `None` for a reapable item; the refusal token otherwise.
    pub reason: Option<&'static str>,
    /// Operator-facing sentence for `reason`.
    pub reason_detail: Option<&'static str>,
    pub is_dirty: bool,
    /// Whether [`Self::is_dirty`] is a MEASUREMENT (`census::WorktreeCensus::
    /// is_dirty_known`) or the fail-closed default an UNREADABLE tree gets.
    ///
    /// The gate does not care — G1 refuses either way, which is the point of
    /// the fail-closed bool. This surface does: the panel and the orphan
    /// report *describe* the row, and "uncommitted work in this tree" is a
    /// fabrication when `git status` never answered. Carried so a triage list
    /// can say "could not read it" instead of inventing WIP.
    pub is_dirty_known: bool,
    pub building: bool,
    pub pinned: bool,
    pub landed_in_main: Option<bool>,
    /// Real (non-junctioned) bytes attributable to this worktree — what the
    /// operator actually gets back.
    pub attributable_bytes: u64,
    /// Junction reparse points that must be unlinked BEFORE any recursive
    /// delete (INV-W4). Rendered so the operator sees they are links.
    pub junctioned_paths: Vec<String>,
    /// HEAD the cached census saw for this worktree. Not part of the wire;
    /// it is the echoed incarnation the on-demand removal re-checks live.
    #[serde(skip)]
    pub census_head_sha: Option<String>,
    /// Birth time the cached census recorded (see `reclaim::dir_birth_time`).
    #[serde(skip)]
    pub census_dir_created_at: Option<String>,
    /// coord's own reason string for the instruction (e.g.
    /// `worktree:lifecycle:pr_merged`) — provenance for a reapable item.
    pub coord_reason: Option<String>,

    // --- WIP custody / attribution (plan `2026-08-22-wip-custody-rebuild-
    // survivable-attribution`, Phase 3) ---------------------------------------
    //
    // Before this, the operator saw `"Uncommitted work in this tree (G1) —
    // commit or stash it first."` beside `31.3 GB` and had NO WAY to learn
    // whose it was. This block is that answer, at the exact surface where the
    // complaint bites.
    /// **Always populated, NEVER blank.** One of `"<name> (session <short>)"`,
    /// `"session <id>"`, `"session <id> (unresolvable)"` (a ghost — id
    /// stamped, but no name-file and no transcript in any of the five
    /// `C:/claude/.claude-*` account roots), the literal `"unattributed"`, or
    /// `"unattributed-partial-coord-index"` — no source spoke, but the coord
    /// ownership index was a PREFIX of the ledger (the cursor walk stopped
    /// early), so the absence of an owner is NOT established for this row.
    /// Matches coord's shipped precedent, `GET
    /// /coord/trees/wip-owners/:device_id` ("ownership join (honest
    /// `unattributed`)").
    pub session_label: String,
    /// The owning session id, when any source produced one.
    pub session_id: Option<String>,
    /// The resolved human-readable name, when one could be resolved.
    pub session_name: Option<String>,
    /// `custody_record` | `coord_allocation` | `coord_branch_author` |
    /// `commit_trailer` | `none` | `none_partial_coord_index` — WHICH source
    /// spoke (the last: none did, over a PARTIAL coord index). Rendered so a weak
    /// answer can never be mistaken for a strong one.
    pub attribution_source: &'static str,
    /// `strong` | `evidential` | `weak` | `none`.
    pub attribution_confidence: &'static str,
    /// Last turn the owning session wrote its custody record.
    pub last_seen: Option<String>,
    /// Seconds since [`Self::last_seen`]. `None` = UNKNOWN, never "just seen".
    pub last_seen_age_secs: Option<i64>,
    /// Tri-state. `None` = unknowable — never fabricated as `false`. Keyed on
    /// `last_seen`, NEVER on the record's `pid` (which is `$PPID` in bash's
    /// namespace and is not a Win32 pid).
    pub owner_live: Option<bool>,
    /// The custody record exists but its `last_seen` is older than
    /// [`custody::CUSTODY_STALE_AFTER_SECS`] — evidence of a PAST owner.
    pub custody_stale: bool,
    /// The session id resolved to nothing at all (a ghost).
    pub session_unresolvable: bool,
    pub work_unit_id: Option<String>,
    pub plan_slug: Option<String>,
    /// `refs/wip/<session-id>` — the Phase-2 snapshot of this tree's dirty
    /// tracked content.
    pub wip_ref: Option<String>,
    pub wip_commit: Option<String>,
    /// Verbatim hook state. `captured` is the ONLY value meaning the work is
    /// snapshotted; `probe_failed` is deliberately NOT `clean`.
    pub wip_state: Option<String>,
    /// The session's own one-line statement of what it was doing, from the
    /// custody record. Rendered because the operator's question is not only
    /// "whose is this" but "what was it for".
    pub intent: Option<String>,
    /// The `CLAUDE_CONFIG_DIR` whose `projects/` holds this session's
    /// transcript — the root a `--resume` must run under. `None` for a ghost,
    /// and NEVER guessed: a resume under the wrong root fails with a message
    /// that reads exactly like "that session never existed".
    pub config_dir: Option<String>,
    /// HEAD of the worktree — carried so the orphan report can describe the
    /// WIP without a second census read.
    pub head_sha: Option<String>,
    /// `now - committer-time-of-HEAD`, in seconds.
    pub head_age_secs: Option<i64>,
}

/// Aggregate counts for the panel header, plus the machine's free-space
/// headroom.
///
/// ## Why the disk half lives here (INV-D1)
///
/// "How much room is left?" and "what can I safely reclaim?" are the same
/// question to a user staring at a full disk, but they have completely
/// different availability: the reclaim half depends on a census walk that can
/// take hours and on coord's decision, while the free-space half depends on
/// neither. Carrying both here lets the panel answer the disk question on the
/// cold-start path, mid-walk, and with coord unreachable — the conditions
/// under which the old PowerShell preview refused to answer at all.
///
/// The volume fields come from the decoupled 60 s publisher
/// ([`census::spawn_volume_publisher`]), NOT from the census snapshot's
/// `volumes` (which is as old as the walk). When no sample exists yet,
/// `volumes` is empty AND `volumes_status` is `pending` — the pair is the
/// honesty contract: empty-with-`pending` is UNKNOWN, never "0 bytes free".
#[derive(Debug, Clone, Serialize, Default)]
pub struct SurveySummary {
    pub reapable: usize,
    pub blocked: usize,
    /// Bytes that pressing "Clean up safe worktrees" would free.
    pub reclaimable_bytes: u64,

    // --- Attribution coverage (Phase 3) -------------------------------------
    // The plan's acceptance says: report the attribution rate. It ALSO says the
    // "594 operable worktrees" denominator is not reproducible (independent
    // counts give 1,246-1,257), so the rate is stated against a NAMED
    // predicate rather than an inherited figure. Two denominators are reported
    // because they answer different questions:
    //
    //   * `attributed` / `surveyed`  — the whole surveyed population
    //     (census-admitted, canonical checkouts excluded — the same set
    //     `items` covers).
    //   * `wip_attributed` / `wip_surveyed` — worktrees the census reports
    //     DIRTY. This is the population the plan is actually about: the ones
    //     holding real uncommitted WIP.
    /// Surveyed worktrees (== `items.len()`), the denominator of
    /// [`Self::attribution_rate`]. Canonical checkouts are excluded (counted
    /// separately as `canonical_excluded`).
    pub surveyed: usize,
    /// Surveyed worktrees for which SOME source named an owning session.
    pub attributed: usize,
    /// Surveyed worktrees rendering the literal `unattributed` — no source
    /// named an owner AND the coord ownership index covered the whole ledger
    /// (or coord was unreachable, which [`Self::coord_ownership_reachable`]
    /// states). Rows with no owner over a PARTIAL index are NOT counted here;
    /// see [`Self::unattributed_partial_coord_index`].
    pub unattributed: usize,
    /// Surveyed worktrees with no owner from any source while the coord
    /// ownership index was PARTIAL ([`Self::coord_ownership_partial`]) —
    /// rendered `unattributed-partial-coord-index`. Their allocation row may
    /// sit on a page the cursor walk never read, so they are a coverage gap,
    /// not a confident "nobody owns this".
    /// `unattributed + unattributed_partial_coord_index == surveyed - attributed`.
    pub unattributed_partial_coord_index: usize,
    /// `attributed / surveyed`. `None` — never `0.0` — when nothing was
    /// surveyed, because an empty census says nothing about coverage.
    pub attribution_rate: Option<f64>,
    /// Worktrees the census reports dirty **and says it measured** — the WIP
    /// population, and the denominator of [`Self::wip_attribution_rate`].
    ///
    /// Deliberately NOT "every row with `is_dirty == true`". `is_dirty` is a
    /// fail-closed bool, so an UNREADABLE tree publishes `true` alongside the
    /// trees that really hold work; counting those here made this figure — and
    /// the rate derived from it — silently mix a measurement with an absence
    /// of one. They are counted in [`Self::wip_unreadable`] instead, so the
    /// two populations add up to the old number and neither is lost.
    pub wip_surveyed: usize,
    pub wip_attributed: usize,
    /// Of [`Self::wip_attributed`], how many came from the per-turn custody
    /// record rather than the weak commit trailer. Reported separately because
    /// the trailer names the last COMMITTER, not the session that made the
    /// edits.
    pub wip_attributed_by_custody: usize,
    pub wip_attribution_rate: Option<f64>,
    /// Worktrees whose dirtiness could NOT be measured (`is_dirty == true`
    /// only because [`SurveyItem::is_dirty_known`] is `false` — `git status`
    /// timed out, failed to spawn, or exited non-zero on a tree whose `.git`
    /// is present or undeterminable).
    ///
    /// Reported separately and never folded into [`Self::wip_surveyed`]: a
    /// non-zero value here means the WIP figures are a LOWER BOUND over a
    /// population this many rows short, which is a different statement from
    /// "this many trees hold work". Persistent non-zero is an operational
    /// signal in its own right — a wedged git, a dead mount, a permissions
    /// fault — and the runner's own log carries the matching WARN from
    /// [`super::dirty::probe_reclaim_dirty_with`].
    pub wip_unreadable: usize,
    /// How many of the five `C:/claude/.claude-*` account roots the name/ghost
    /// resolver actually walked. `0` means resolution was NOT ATTEMPTED — a
    /// reader must not read the ghost count as real in that case (a
    /// single-root lookup reports a 92% failure rate that is an artifact of
    /// where it looked).
    pub session_roots_scanned: usize,
    /// Worktrees whose session id resolved to nothing at all (ghosts).
    pub session_ghosts: usize,
    /// coord answered the ownership read. `false` ⇒ sources 2 and 3 were
    /// UNAVAILABLE, so a low rate is a coverage gap, not an absence of owners.
    pub coord_ownership_reachable: bool,
    /// Present when `coord_ownership_reachable == false`.
    pub coord_ownership_error: Option<String>,
    /// Present when coord answered but the cursor walk over
    /// `GET /coord/sessions/worktrees` stopped before its last page. The index
    /// is then a PREFIX of the ledger, and every ownerless row is labelled
    /// `unattributed-partial-coord-index` (counted in
    /// [`Self::unattributed_partial_coord_index`]) rather than `unattributed`.
    pub coord_ownership_partial: Option<String>,

    // --- Volume headroom (disk-monitoring Phase 1, step 3) ---
    /// Free/total bytes per mounted volume. EMPTY while `volumes_status` is
    /// `pending` — read the status before reading this.
    pub volumes: Vec<census::VolumeReport>,
    /// `pending` (never sampled — UNKNOWN) | `fresh` | `stale`.
    pub volumes_status: CensusStatus,
    /// RFC3339 instant of the sample. `None` while `pending`.
    pub volumes_observed_at: Option<String>,
    /// Age of the sample in seconds — what the panel renders as "as of Nm
    /// ago". `None` while `pending`.
    pub volumes_age_secs: Option<u64>,
    /// Total free bytes across every sampled volume. `None` — NOT `0` —
    /// while `pending`.
    pub free_bytes_total: Option<u64>,
    /// Total capacity across every sampled volume. `None` while `pending`.
    pub total_bytes_total: Option<u64>,
    /// One operator-facing sentence describing the reading's provenance.
    /// Always present, and explicitly says "not known" rather than implying
    /// an empty or full disk.
    pub volumes_note: String,
}

/// A volume sample older than this is flagged `stale` — 5× the publisher's
/// 60 s default cadence, so a single missed tick does not cry wolf while a
/// dead publisher is surfaced within minutes.
const VOLUME_STALE_AFTER_SECS: u64 = 300;

impl SurveySummary {
    /// Fill the volume half from the publisher's latest sample.
    ///
    /// Called on EVERY survey path — including the cold-start arm where the
    /// census is still `pending` — because the disk question is answerable
    /// even when the worktree question is not. That asymmetry is the whole
    /// point of INV-D1.
    fn with_volume_sample(
        mut self,
        sample: Option<&census::VolumeSample>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        let h = volume_headroom(sample, now);
        self.volumes = h.volumes;
        self.volumes_status = h.status;
        self.volumes_observed_at = h.observed_at;
        self.volumes_age_secs = h.age_secs;
        self.free_bytes_total = h.free_bytes_total;
        self.total_bytes_total = h.total_bytes_total;
        self.volumes_note = h.note;
        self
    }
}

/// The volume half of a disk-facing surface, computed once and shared by every
/// consumer (this module's worktree survey and
/// [`super::disk_survey`]'s reclaim preview) so the two can never disagree
/// about how much room is left or how old the reading is.
///
/// `sample: None` is UNKNOWN: `status` is `pending`, every byte total is
/// `None` — **never `0`** — and `note` says so in words.
#[derive(Debug, Clone)]
pub(super) struct VolumeHeadroom {
    pub(super) volumes: Vec<census::VolumeReport>,
    pub(super) status: CensusStatus,
    pub(super) observed_at: Option<String>,
    pub(super) age_secs: Option<u64>,
    pub(super) free_bytes_total: Option<u64>,
    pub(super) total_bytes_total: Option<u64>,
    pub(super) note: String,
}

pub(super) fn volume_headroom(
    sample: Option<&census::VolumeSample>,
    now: chrono::DateTime<chrono::Utc>,
) -> VolumeHeadroom {
    let Some(sample) = sample else {
        return VolumeHeadroom {
            volumes: Vec::new(),
            status: CensusStatus::Pending,
            observed_at: None,
            age_secs: None,
            free_bytes_total: None,
            total_bytes_total: None,
            note: "Free space has not been sampled yet this session — this is UNKNOWN, not zero. \
                   The volume publisher samples every mounted volume once a minute."
                .to_string(),
        };
    };
    let age_secs = (now - sample.taken_at).num_seconds().max(0) as u64;
    let status = if age_secs <= VOLUME_STALE_AFTER_SECS {
        CensusStatus::Fresh
    } else {
        CensusStatus::Stale
    };
    VolumeHeadroom {
        free_bytes_total: Some(
            sample
                .volumes
                .iter()
                .fold(0u64, |acc, v| acc.saturating_add(v.free_bytes)),
        ),
        total_bytes_total: Some(
            sample
                .volumes
                .iter()
                .fold(0u64, |acc, v| acc.saturating_add(v.total_bytes)),
        ),
        note: format!(
            "Free space as of {} ago, across {} volume{}{}.",
            humanize_secs(age_secs),
            sample.volumes.len(),
            if sample.volumes.len() == 1 { "" } else { "s" },
            if status == CensusStatus::Stale {
                " (stale — the volume publisher is overdue)"
            } else {
                ""
            },
        ),
        volumes: sample.volumes.clone(),
        status,
        observed_at: Some(sample.taken_at.to_rfc3339()),
        age_secs: Some(age_secs),
    }
}

/// Freshness of the disk census the survey is derived from. This is the
/// UX-honesty contract: the panel MUST be able to say "as of Nm ago", and MUST
/// never render a pending census as an authoritative "nothing to clean".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CensusStatus {
    /// No census walk has completed yet this boot — `items` is empty because
    /// we do not KNOW, not because there is nothing.
    #[default]
    Pending,
    /// Snapshot within [`CENSUS_STALE_AFTER_SECS`].
    Fresh,
    /// Snapshot older than that — still shown, but flagged.
    Stale,
}

impl CensusStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CensusStatus::Pending => "pending",
            CensusStatus::Fresh => "fresh",
            CensusStatus::Stale => "stale",
        }
    }
}

/// Query string of `GET /agent-worktrees/reclaimable`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SurveyQuery {
    /// `?refresh=1` — kick a fresh census walk in the BACKGROUND. Not the
    /// default path, and never awaited beyond [`SurveyQuery::wait`]: a walk
    /// takes minutes, so the response still comes from the cached snapshot
    /// with `census_refreshing: true`.
    #[serde(default)]
    pub refresh: Option<String>,
    /// Bounded override of the snapshot wait, capped at
    /// [`MAX_CENSUS_WAIT_SECS`].
    #[serde(default)]
    pub wait_secs: Option<u64>,
}

impl SurveyQuery {
    pub fn refresh_requested(&self) -> bool {
        matches!(
            self.refresh.as_deref(),
            Some("1" | "true" | "yes" | "on" | "")
        )
    }

    pub fn wait(&self) -> Duration {
        Duration::from_secs(
            self.wait_secs
                .unwrap_or(DEFAULT_CENSUS_WAIT_SECS)
                .min(MAX_CENSUS_WAIT_SECS),
        )
    }
}

/// Body of `GET /agent-worktrees/reclaimable`.
#[derive(Debug, Clone, Serialize)]
pub struct Survey {
    pub device_id: Option<Uuid>,
    /// `true` when the coord decision this answer rests on was ANSWERED by
    /// coord — a live pull made for this request, or a last-good pull no older
    /// than 600 s (see [`Survey::coord_pull_source`] and
    /// [`Survey::coord_pull_age_secs`] for which, and how old). `false` when
    /// there is no such decision; the panel then says so instead of implying
    /// "nothing to clean". An over-age snapshot never makes this `true`.
    ///
    /// SCOPE: this describes the decision the ANSWER used. It says nothing
    /// about whether the background poller is working now, which is the only
    /// thing that can remove a worktree on its own. Read [`Survey::poller`]
    /// for that. The distinction is not academic — from 2026-07-28 to 08-01
    /// this field read `true` on every request while the poller failed 100 %
    /// of its pulls for five days.
    pub coord_reachable: bool,
    /// Present when `coord_reachable == false`.
    pub coord_error: Option<String>,
    /// Which pull the coord half rests on: `"live"` (made for this request),
    /// `"poller_snapshot"` (the reclaim poller's last-good pull) or
    /// `"on_demand_snapshot"` (an earlier survey's pull). `null` when there
    /// is no pull (`coord_reachable == false`).
    pub coord_pull_source: Option<PullSource>,
    /// RFC3339 time coord answered that pull. `null` when there is no pull.
    pub coord_pull_taken_at: Option<String>,
    /// Age of that pull in seconds when the survey SELECTED it — `0` for a
    /// live pull — so a snapshot admitted at the 600 s bound is never reported
    /// past it. `null` when there is no pull.
    pub coord_pull_age_secs: Option<u64>,
    /// Health of the BACKGROUND POLLER — the executor. A subsystem's health
    /// signal must report on its OUTPUT, not on the inputs of whoever asked.
    pub poller: reclaim::PollerHealth,
    /// Echo of coord's remove arming flag — informational only. The
    /// on-demand path deliberately does NOT depend on it.
    pub remove_armed: bool,
    /// Canonical repo checkouts filtered out of the list (never reclaimable).
    /// Reported as a count so the omission is visible, not silent.
    pub canonical_excluded: usize,
    pub items: Vec<SurveyItem>,
    pub summary: SurveySummary,

    // --- Census freshness (UX honesty — never present stale data as live) ---
    /// `pending` | `fresh` | `stale`.
    pub census_status: CensusStatus,
    /// RFC3339 wall-clock time the underlying disk census was taken.
    /// `None` while `census_status == pending`.
    pub census_taken_at: Option<String>,
    /// Age of that snapshot in seconds — what the panel renders as
    /// "as of Nm ago".
    pub census_age_secs: Option<u64>,
    /// How long the snapshot's walk took to build (ms). Explains the cadence
    /// to the operator: on a real machine this is minutes.
    pub census_build_ms: Option<u64>,
    /// A census walk is running right now (periodic tick or `?refresh=1`).
    pub census_refreshing: bool,
    /// One operator-facing sentence describing the data's provenance. Always
    /// present, and explicitly says "not ready" rather than implying empty.
    pub census_note: String,
}

// ---------------------------------------------------------------------------
// Wire types — `POST /agent-worktrees/reclaim`.
// ---------------------------------------------------------------------------

/// Body of `POST /agent-worktrees/reclaim`.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ReclaimRequest {
    /// Ids (from the survey) to reclaim. `None`/absent = every currently
    /// reapable item.
    #[serde(default)]
    pub ids: Option<Vec<String>>,
    /// Re-run every guard and report the verdict WITHOUT touching disk.
    #[serde(default)]
    pub dry_run: bool,
}

/// One successfully removed worktree.
#[derive(Debug, Clone, Serialize)]
pub struct RemovedItem {
    pub id: String,
    pub worktree_path: String,
    pub repo: String,
    /// Real bytes reclaimed (from the survey's attribution).
    pub freed_bytes: u64,
    /// `true` when `dryRun` was set — nothing was actually removed.
    pub dry_run: bool,
}

/// One refused worktree, with the guard that refused it.
#[derive(Debug, Clone, Serialize)]
pub struct SkippedItem {
    pub id: String,
    pub worktree_path: String,
    pub reason: &'static str,
    pub detail: String,
}

/// Body of `POST /agent-worktrees/reclaim`.
#[derive(Debug, Clone, Serialize, Default)]
pub struct ReclaimOutcome {
    pub removed: Vec<RemovedItem>,
    pub skipped: Vec<SkippedItem>,
    pub dry_run: bool,
    /// Freshness of the census the CANDIDATE SET was derived from. The guards
    /// themselves are always re-evaluated against live disk immediately before
    /// removal — this only tells the caller how current the *candidate list*
    /// was, so `pending` (nothing surveyed yet) is never mistaken for
    /// "nothing was reclaimable".
    pub census_status: CensusStatus,
    pub census_age_secs: Option<u64>,
}

// ---------------------------------------------------------------------------
// Path normalization — one id shape, case/separator insensitive on Windows.
// ---------------------------------------------------------------------------

/// Normalize a worktree path into the stable `id` used on the wire:
/// backslashes → forward slashes, lowercased, no trailing slash.
pub fn norm_path(p: &str) -> String {
    let s = p.replace('\\', "/");
    let s = s.trim_end_matches('/');
    s.to_lowercase()
}

// ---------------------------------------------------------------------------
// Survey — GET /agent-worktrees/reclaimable
// ---------------------------------------------------------------------------

/// Facts about one worktree assembled from the census + coord's decision,
/// before classification.
struct Assembled {
    census: WorktreeCensus,
    facts: CandidateFacts,
    junctioned_paths: Vec<String>,
    coord_reason: Option<String>,
    /// Phase 3 — WHO owns this worktree, resolved through the documented
    /// source order. Never blank; see [`custody::resolve_attribution`].
    attribution: Attribution,
}

/// Build the survey: coord's decision ⋈ this device's most recent on-disk
/// census snapshot, with the runner-local G6 guard applied on top.
///
/// ## Why this reads a CACHED census
///
/// The census walk ([`census::build_and_publish`]) can take hours (thousands
/// of worktrees under the workspace root, ~10 `git` spawns per row plus
/// recursive sizing of every non-junctioned `node_modules`/`target`). Running
/// it inline per request made this endpoint hang for the whole walk. It now
/// reads the snapshot the census task publishes — upsert-merged per chunk
/// while a walk is in flight, replaced on walk completion — and REPORTS ITS
/// AGE, never presenting a stale snapshot as live. Removal still re-checks
/// live disk ([`execute_targets`]), so a stale snapshot can never authorize a
/// deletion.
///
/// ## Always answers
///
/// Cold start (no snapshot yet) waits at most [`SurveyQuery::wait`] and then
/// returns `census_status: "pending"` with an empty `items` and an explicit
/// note — an honest "not ready", never a hang and never a misleading
/// "nothing to clean".
///
/// Never errors on a coord failure either — it degrades to
/// `coord_reachable: false` with every item blocked as `coord-unreachable`,
/// the honest fail-safe (no decision ⇒ no eligibility).
///
/// ## Where coord's half comes from
///
/// `policy` decides ([`choose_pull`]). Under [`PullPolicy::SnapshotFirst`] an
/// in-bound last-good pull ([`reclaim::last_good_pull`]) is served with NO
/// coord request, and the answer names its source and age; otherwise, and
/// always under [`PullPolicy::LiveOnly`], a live pull is made under the 15 s
/// on-demand timeout. A live pull that fails while only an over-age snapshot
/// exists reads `coord_reachable: false`, exactly as before.
pub async fn survey(query: SurveyQuery, policy: PullPolicy) -> Result<Survey, String> {
    let previous = census::latest_census();

    // `?refresh=1` — kick a walk in the BACKGROUND. Deliberately not the
    // default path, and never awaited past the bounded wait below.
    if query.refresh_requested() && census::spawn_census_rebuild() {
        info!("agent_worktrees: survey requested an explicit census refresh (background)");
    }

    // coord's decision and the bounded snapshot wait run CONCURRENTLY, so the
    // worst case is max(coord 15s timeout, wait ≤10s), not their sum.
    let wait_for = if query.refresh_requested() {
        // Wait for something strictly NEWER than what we already had.
        previous.as_ref().map(|s| s.taken_at)
    } else {
        // Any snapshot at all; returns instantly when one already exists.
        None
    };
    // The coord ownership read (sources 2+3) joins the SAME concurrency
    // group, so the worst case stays max(15s, SURVEY_WALK_BUDGET = 20s,
    // wait <=10s) rather than their sum. The ownership read is a multi-page
    // cursor walk; its budget bounds the whole walk, and running out after
    // page one yields a PARTIAL index (`coord_ownership_partial`), not a hang.
    let now_at_choice = chrono::Utc::now();
    let current_device = census::load_device_id_pub();
    let current_base = qontinui_runner_lib::profiles::connected_coord_base();
    // LiveOnly (`reclaim_now`, the removal path) never reads the store at all.
    let last_good = match policy {
        PullPolicy::SnapshotFirst => reclaim::last_good_pull(),
        PullPolicy::LiveOnly => None,
    };
    let choice = choose_pull(
        policy,
        last_good,
        current_device.zip(current_base.as_deref()),
        now_at_choice,
    );
    let coord_half = async {
        match choice {
            PullChoice::Snapshot { snap, age_secs } => {
                let provenance = PullProvenance::of_snapshot(&snap, age_secs);
                Ok(Some((snap.device_id, snap.pull, provenance)))
            }
            PullChoice::Live => reclaim::fetch_pull(
                reclaim::ON_DEMAND_PULL_TIMEOUT,
                reclaim::PullTaker::OnDemand,
            )
            .await
            .map(|o| {
                o.map(|(id, p, taken_at)| {
                    (id, std::sync::Arc::new(p), PullProvenance::live(taken_at))
                })
            }),
        }
    };
    let (pull, waited, ownership) = tokio::join!(
        coord_half,
        census::wait_for_census_after(wait_for, query.wait()),
        custody::coord::fetch_ownership(custody::coord::SURVEY_WALK_BUDGET)
    );

    let (ownership, ownership_error) = match ownership {
        Ok(Some(o)) => {
            if let Some(p) = &o.partial {
                warn!("agent_worktrees: coord ownership index is PARTIAL: {p}");
            }
            (Some(o), None)
        }
        Ok(None) => (None, Some("no coord_url configured".to_string())),
        Err(e) => {
            // NEVER fatal: attribution degrades to the custody record and the
            // commit trailer, and the summary says coord was unreachable so a
            // low rate reads as a coverage gap rather than an absence of
            // owners.
            warn!("agent_worktrees: coord ownership read failed: {e}");
            (None, Some(e))
        }
    };

    // The name/ghost index sweeps ALL five `C:/claude/.claude-*` account roots
    // plus `~/.qontinui/session-names/`. Built ONCE per survey: only 9 of 111
    // sessions resolve inside `.claude-gmail` alone, so a single-root lookup
    // reports a 92% failure rate that is an artifact of where it looked -- and
    // a per-worktree sweep of ~3,400 transcripts across ~1,250 worktrees would
    // be quadratic. `spawn_blocking` keeps the directory walk off the async
    // reactor.
    // `cached()` memoizes for 60 s: the panel POLLS this route, and the scan's
    // answer changes on the timescale of a session starting.
    let directory = spawn_blocking_tracked(SessionDirectory::cached)
        .await
        .unwrap_or_else(|e| {
            // Degrade to a FRESH (blocking) walk rather than to `empty()`: an
            // empty index makes every session look like a ghost, which is the
            // false report this whole module exists to prevent.
            warn!("agent_worktrees: session directory scan panicked: {e} — rescanning inline");
            std::sync::Arc::new(SessionDirectory::discover())
        });

    let (device_id, pull, coord_error) = match pull {
        Ok(Some((id, p, provenance))) => (Some(id), Some((p, provenance)), None),
        Ok(None) => (
            None,
            None,
            Some("no device_id / coord_url configured".to_string()),
        ),
        Err(e) => {
            warn!("agent_worktrees: coord reclaim pull failed: {e}");
            (None, None, Some(e))
        }
    };

    // `waited` is the newer snapshot when one arrived in time; otherwise fall
    // back to whatever we already had (possibly still `None` on cold start).
    let snapshot = waited.or_else(census::latest_census).or(previous);

    // The free-space half is read from the 60s volume publisher, NOT from the
    // census snapshot — that is the whole point of decoupling them, and it is
    // why this line has no `?`, no await on coord and no dependency on the
    // walk: `None` here is an honest UNKNOWN, rendered as such.
    let volume_sample = census::latest_volume_sample();

    Ok(assemble_survey(
        snapshot.as_ref(),
        pull.as_ref()
            .map(|(p, provenance)| (p.as_ref(), provenance)),
        device_id,
        coord_error,
        census::census_build_active(),
        volume_sample.as_ref(),
        chrono::Utc::now(),
        &directory,
        ownership.as_ref(),
        ownership_error,
    ))
}

/// PURE assembly of the survey response from an (optional) census snapshot and
/// an (optional) coord pull. Split out from [`survey`] so the cold-start /
/// freshness behaviour is unit-testable without a disk walk or coord.
fn assemble_survey(
    snapshot: Option<&CensusSnapshot>,
    // coord's decision and where it came from; `None` = no decision.
    pull: Option<(&ReclaimPull, &PullProvenance)>,
    coord_device_id: Option<Uuid>,
    coord_error: Option<String>,
    census_refreshing: bool,
    volume_sample: Option<&census::VolumeSample>,
    now: chrono::DateTime<chrono::Utc>,
    // --- Phase 3 attribution inputs ---
    directory: &SessionDirectory,
    ownership: Option<&CoordOwnership>,
    ownership_error: Option<String>,
) -> Survey {
    let provenance = pull.map(|(_, prov)| *prov);
    let pull = pull.map(|(p, _)| p);
    let coord_reachable = pull.is_some();
    let remove_armed = pull.is_some_and(|p| p.remove_armed);
    // The age measured at selection, not against `now`: see
    // [`PullProvenance::age_secs`].
    let coord_pull_age_secs = provenance.map(|p| p.age_secs);
    let coord_pull_source = provenance.map(|p| p.source);
    let coord_pull_taken_at = provenance.map(|p| p.taken_at.to_rfc3339());
    let pull_clause = coord_pull_clause(coord_pull_source, coord_pull_age_secs);

    let Some(snapshot) = snapshot else {
        // Cold start: we do NOT know what is on disk, and we say so.
        return Survey {
            device_id: coord_device_id,
            coord_reachable,
            coord_error,
            coord_pull_source,
            coord_pull_taken_at,
            coord_pull_age_secs,
            poller: reclaim::poller_health(),
            remove_armed,
            canonical_excluded: 0,
            items: Vec::new(),
            // INV-D1: the census being pending says NOTHING about free space.
            // The disk answer is filled in here exactly as it is on the warm
            // path — a cold start that renders "unknown free space" because
            // an unrelated walk has not finished is the failure this plan
            // exists to remove.
            summary: SurveySummary {
                // Cold start: NOTHING was surveyed, so `attribution_rate`
                // stays `None`. A `0.0` here would read as "we looked and
                // found no owners", which is the opposite of the truth.
                session_roots_scanned: directory.roots_scanned(),
                coord_ownership_reachable: ownership.is_some(),
                coord_ownership_error: ownership_error.clone(),
                coord_ownership_partial: ownership.and_then(|o| o.partial.clone()),
                ..SurveySummary::default()
            }
            .with_volume_sample(volume_sample, now),
            census_status: CensusStatus::Pending,
            census_taken_at: None,
            census_age_secs: None,
            census_build_ms: None,
            census_refreshing,
            census_note: if census_refreshing {
                format!(
                    "No disk snapshot yet — the first census walk of this session is still \
                     running. This list is not 'nothing to clean up', it is 'not known yet'. \
                     {pull_clause}"
                )
            } else {
                format!(
                    "No disk snapshot yet — the census has not completed a walk this session. \
                     This list is not 'nothing to clean up', it is 'not known yet'. \
                     {pull_clause}"
                )
            },
        };
    };

    let age_secs = (now - snapshot.taken_at).num_seconds().max(0) as u64;
    let status = if age_secs <= CENSUS_STALE_AFTER_SECS {
        CensusStatus::Fresh
    } else {
        CensusStatus::Stale
    };

    let (items, canonical_excluded) = build_survey_items(
        &snapshot.req.worktrees,
        pull,
        directory,
        ownership,
        now.timestamp(),
    );
    let mut summary = SurveySummary {
        reapable: items.iter().filter(|i| i.status == "reapable").count(),
        blocked: items.iter().filter(|i| i.status == "blocked").count(),
        reclaimable_bytes: items
            .iter()
            .filter(|i| i.status == "reapable")
            .map(|i| i.attributable_bytes)
            .sum(),
        session_roots_scanned: directory.roots_scanned(),
        coord_ownership_reachable: ownership.is_some(),
        coord_ownership_error: ownership_error,
        coord_ownership_partial: ownership.and_then(|o| o.partial.clone()),
        ..Default::default()
    };
    summarize_attribution(&items, &mut summary);
    let summary = summary.with_volume_sample(volume_sample, now);

    Survey {
        device_id: Some(snapshot.req.device_id),
        coord_reachable,
        coord_error,
        coord_pull_source,
        coord_pull_taken_at,
        coord_pull_age_secs,
        poller: reclaim::poller_health(),
        remove_armed,
        canonical_excluded,
        items,
        summary,
        census_status: status,
        census_taken_at: Some(snapshot.taken_at.to_rfc3339()),
        census_age_secs: Some(age_secs),
        census_build_ms: Some(snapshot.build_ms),
        census_refreshing,
        census_note: format!(
            "Disk state as of {} ago{}{}. {pull_clause} Removal always re-checks live disk \
             before deleting anything.",
            humanize_secs(age_secs),
            if status == CensusStatus::Stale {
                " (stale — the census walk is overdue)"
            } else {
                ""
            },
            if census_refreshing {
                "; a fresh walk is running now"
            } else {
                ""
            }
        ),
    }
}

/// The `census_note` sentence naming where coord's half came from and how old
/// it is, so an operator never reads a reused decision as a live one.
fn coord_pull_clause(source: Option<PullSource>, age_secs: Option<u64>) -> String {
    let age = humanize_secs(age_secs.unwrap_or(0));
    match source {
        Some(PullSource::Live) => "Coord decision: a live pull made for this request.".to_string(),
        Some(PullSource::PollerSnapshot) => {
            format!("Coord decision: the reclaim poller's pull from {age} ago.")
        }
        Some(PullSource::OnDemandSnapshot) => {
            format!("Coord decision: an earlier on-demand pull from {age} ago.")
        }
        None => {
            // Neutral: this arm covers both a failed pull and an unconfigured
            // device / coord base (no request made); `coord_error` says which.
            "Coord decision: none, so nothing is reclaimable.".to_string()
        }
    }
}

/// `95` → `"1m 35s"`. Small, allocation-cheap, and only used for the note.
pub(super) fn humanize_secs(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{}m {}s", mins, secs % 60);
    }
    format!("{}h {}m", mins / 60, mins % 60)
}

/// True when `path` IS the canonical checkout of `repo` (not a worktree of
/// it). The census enumerates the canonical tree too; it is never a reclaim
/// candidate, so it is filtered out (and counted, so the omission is visible).
///
/// **Structural first, root-derived second — because the root can now move.**
/// Before slice 1 the root was effectively immutable: the hardcoded
/// `D:/qontinui-root` literal answered on every boot, so comparing against
/// [`default_canonical_path`] was as good as comparing against the truth. The
/// root is now resolved (`$QONTINUI_ROOT` → `$QONTINUI_WORKSPACE_ROOT` → the
/// `paths.workspace_root` setting → the executable's ancestry), which opens two
/// ways for a *genuine* canonical checkout to slip past a purely root-derived
/// comparison and into the reclaim candidate list:
///
/// 1. the root does not resolve at all, so there is nothing to compare against;
/// 2. the root resolves *differently* than it did when the census row was taken
///    — and [`survey`] reads a **cached** census, so rows routinely outlive the
///    resolution that produced them.
///
/// [`is_canonical_repo_root`](census::is_canonical_repo_root) settles both: a
/// `.git` **directory** (not a worktree's `.git` file) under a `qontinui-*` name
/// is a canonical clone no matter which root resolved. The root-derived check is
/// kept as a second chance for a canonical checkout that is not on disk right
/// now, and the `Err` arm answers `true` — "cannot rule this out" — because this
/// filter guards against deletion, where the safe answer to an unanswerable
/// question is to exclude the row, never to expose it.
fn is_canonical_checkout(repo: &str, path: &str) -> bool {
    is_canonical_checkout_decision(
        census::is_canonical_repo_root(Path::new(path)),
        default_canonical_path(repo).ok().as_deref(),
        path,
    )
}

/// Pure core of [`is_canonical_checkout`]: the structural verdict and the
/// derived canonical path are injected, so the two dispositions that guard
/// against deleting a canonical checkout are unit-testable without a workspace
/// root, a census, or a real directory tree. `canonical` is `None` when the
/// path could not be derived at all.
fn is_canonical_checkout_decision(structural: bool, canonical: Option<&Path>, path: &str) -> bool {
    if structural {
        return true;
    }
    match canonical {
        Some(c) => norm_path(&c.to_string_lossy()) == norm_path(path),
        None => true,
    }
}

/// PURE assembly + classification of the survey rows. Split out from
/// [`survey`] so it is unit-testable without coord or a disk walk.
fn build_survey_items(
    worktrees: &[WorktreeCensus],
    pull: Option<&ReclaimPull>,
    directory: &SessionDirectory,
    ownership: Option<&CoordOwnership>,
    now_epoch: i64,
) -> (Vec<SurveyItem>, usize) {
    // coord's cleared `remove` instructions, keyed by normalized path.
    let mut cleared: BTreeMap<String, &ReclaimInstruction> = BTreeMap::new();
    // coord's deferred candidates (forward-compatible; empty on today's coord).
    let mut deferred: BTreeMap<String, (SkipReason, bool)> = BTreeMap::new();
    if let Some(p) = pull {
        for i in &p.instructions {
            if i.action == ReclaimAction::Remove {
                cleared.insert(norm_path(&i.worktree_path), i);
            }
        }
        for b in &p.blocked {
            deferred.insert(
                norm_path(&b.worktree_path),
                (
                    SkipReason::from_coord_token(&b.reason),
                    b.retention.as_deref() == Some("pinned"),
                ),
            );
        }
    }

    let coord_unreachable = pull.is_none();
    let mut canonical_excluded = 0usize;
    let mut assembled: Vec<Assembled> = Vec::new();

    for w in worktrees {
        if is_canonical_checkout(&w.repo, &w.path) {
            canonical_excluded += 1;
            continue;
        }
        let key = norm_path(&w.path);
        let instr = cleared.get(&key).copied();
        let defer = deferred.get(&key).copied();

        let pinned = instr.and_then(|i| i.retention.as_deref()) == Some("pinned")
            || defer.map(|d| d.1).unwrap_or(false);
        // coord's G3 is folded into its defer reason; the runner has no
        // independent session-liveness view here.
        let session_live = defer.map(|d| d.0) == Some(SkipReason::SessionLive);

        let facts = CandidateFacts {
            coord_reapable: instr.is_some(),
            coord_block_reason: defer.map(|d| d.0),
            // Census `is_dirty` is the survey-time G1 signal; the execution
            // path re-runs `git status --porcelain` before touching anything.
            is_dirty: w.is_dirty,
            // The half that says whether the line above is a measurement. The
            // gate does not change; the refusal SENTENCE does.
            is_dirty_known: w.is_dirty_known,
            pinned,
            session_live,
            // Census carries the G6 probe result from the last walk; the
            // execution path re-probes live.
            building: w.building.unwrap_or(false),
            root_exists: true, // enumerated from disk by the census itself
            coord_unreachable,
        };

        assembled.push(Assembled {
            census: w.clone(),
            facts,
            junctioned_paths: instr
                .map(|i| i.junctioned_paths.clone())
                .unwrap_or_else(|| census_junctioned_sinks(w)),
            coord_reason: instr.map(|i| i.reason.clone()),
            attribution: attribute_row(w, directory, ownership, now_epoch),
        });
    }

    let mut items: Vec<SurveyItem> = assembled
        .into_iter()
        .map(|a| {
            let decision = classify(&a.facts);
            let (status, reason, reason_detail) = match decision {
                Decision::Reap => ("reapable", None, None),
                Decision::Skip(r) => ("blocked", Some(r.as_str()), Some(r.detail())),
            };
            SurveyItem {
                id: norm_path(&a.census.path),
                worktree_path: a.census.path.clone(),
                repo: a.census.repo.clone(),
                branch: a.census.branch.clone(),
                status,
                reason,
                reason_detail,
                is_dirty: a.facts.is_dirty,
                // From the FACTS, not the census row, so the field the panel
                // renders and the field `classify` decided on are one value.
                is_dirty_known: a.facts.is_dirty_known,
                building: a.facts.building,
                pinned: a.facts.pinned,
                landed_in_main: a.census.landed_in_main,
                attributable_bytes: a.census.attributable_bytes,
                junctioned_paths: a.junctioned_paths,
                census_head_sha: a.census.head_sha.clone(),
                census_dir_created_at: a.census.dir_created_at.clone(),
                coord_reason: a.coord_reason,
                session_label: a.attribution.session_label,
                session_id: a.attribution.session_id,
                session_name: a.attribution.session_name,
                attribution_source: a.attribution.source,
                attribution_confidence: a.attribution.confidence,
                last_seen: a.attribution.last_seen,
                last_seen_age_secs: a.attribution.last_seen_age_secs,
                owner_live: a.attribution.owner_live,
                custody_stale: a.attribution.custody_stale,
                session_unresolvable: a.attribution.unresolvable,
                work_unit_id: a.attribution.work_unit_id,
                plan_slug: a.attribution.plan_slug,
                wip_ref: a.attribution.wip_ref,
                wip_commit: a.attribution.wip_commit,
                wip_state: a.attribution.wip_state,
                intent: a.attribution.intent,
                config_dir: a.attribution.config_dir,
                head_sha: a.census.head_sha.clone(),
                head_age_secs: a.census.head_age_secs,
            }
        })
        .collect();

    // Reapable first (that is the actionable set), then biggest-first inside
    // each group so the operator sees the best win at the top.
    items.sort_by(|a, b| {
        (a.status != "reapable")
            .cmp(&(b.status != "reapable"))
            .then(b.attributable_bytes.cmp(&a.attributable_bytes))
            .then(a.id.cmp(&b.id))
    });

    (items, canonical_excluded)
}

/// Resolve ONE census row's owner through the documented source order.
///
/// The census already carried the custody record's fields (read at walk time,
/// as two bounded file reads with no subprocess), so this rehydrates a
/// [`CustodyRecord`] from them rather than re-reading disk — the survey must
/// answer from the cached snapshot, exactly like every other fact it reports.
fn attribute_row(
    w: &WorktreeCensus,
    directory: &SessionDirectory,
    ownership: Option<&CoordOwnership>,
    now_epoch: i64,
) -> Attribution {
    let custody = w.custody_session_id.as_ref().map(|_| CustodyRecord {
        session_id: w.custody_session_id.clone(),
        session_name: w.custody_session_name.clone(),
        work_unit_id: w.custody_work_unit_id.clone(),
        plan_slug: w.custody_plan_slug.clone(),
        intent: w.custody_intent.clone(),
        wip_ref: w.custody_wip_ref.clone(),
        wip_commit: w.custody_wip_commit.clone(),
        wip_state: w.custody_wip_state.clone(),
        last_seen: w.custody_last_seen.clone(),
        last_seen_epoch: w.custody_last_seen_epoch,
        ..CustodyRecord::default()
    });
    let coord_owner: Option<CoordOwner> =
        ownership.and_then(|o| o.owner_for(&w.path, &w.repo, w.branch.as_deref()));
    let attribution = custody::resolve_attribution(
        &AttributionInput {
            custody: custody.as_ref(),
            coord: coord_owner.as_ref(),
            trailer_session_id: w.head_session_id.as_deref(),
            trailer_session_name: w.head_session_name.as_deref(),
            now_epoch,
        },
        directory,
    );
    relabel_for_partial_index(attribution, ownership.is_some_and(|o| o.partial.is_some()))
}

/// When NO source named an owner and the coord ownership index was PARTIAL,
/// say so on the row: `unattributed-partial-coord-index` /
/// `none_partial_coord_index`, never the confident `unattributed` / `none`.
/// Any row a source DID attribute is returned unchanged — a partial index
/// weakens only the negative claim. Pure.
fn relabel_for_partial_index(attribution: Attribution, ownership_partial: bool) -> Attribution {
    if ownership_partial && attribution.session_id.is_none() {
        Attribution {
            // Keep everything the resolver did find (custody fields with no
            // id are still evidence); only the label and source change.
            session_label: Attribution::unattributed_in_partial_coord_index().session_label,
            source: custody::AttributionSource::NonePartialCoordIndex.as_str(),
            ..attribution
        }
    } else {
        attribution
    }
}

/// Roll the per-item attributions up into the summary counters.
///
/// Stated against a NAMED predicate, because the plan's own "594 operable
/// worktrees" denominator is not reproducible (independent counts give
/// 1,246-1,257). The predicate here is: **surveyed = every worktree the census
/// walk admitted, minus canonical repo checkouts** — i.e. exactly the set
/// `items` covers, which is the set the operator is looking at.
fn summarize_attribution(items: &[SurveyItem], summary: &mut SurveySummary) {
    summary.surveyed = items.len();
    summary.attributed = items.iter().filter(|i| i.session_id.is_some()).count();
    // Split the ownerless rows by whether the negative claim is established:
    // an ownerless row over a PARTIAL coord index is a coverage gap, counted
    // apart so the headline `unattributed` never includes it.
    summary.unattributed_partial_coord_index = items
        .iter()
        .filter(|i| {
            i.session_id.is_none()
                && i.attribution_source
                    == custody::AttributionSource::NonePartialCoordIndex.as_str()
        })
        .count();
    summary.unattributed =
        summary.surveyed - summary.attributed - summary.unattributed_partial_coord_index;
    // `None`, never `0.0`, on an empty population: an empty census says
    // nothing about coverage (served policy `silent-empty-is-unknown`).
    summary.attribution_rate =
        (summary.surveyed > 0).then(|| summary.attributed as f64 / summary.surveyed as f64);

    // MEASURED dirtiness only. An unreadable tree publishes `is_dirty = true`
    // to fail the G1 gate closed; letting that same `true` into the WIP
    // denominator would report a tree we could not read as a tree holding
    // work, and drag `wip_attribution_rate` down with a row that was never
    // attributable in the first place.
    summary.wip_unreadable = items.iter().filter(|i| !i.is_dirty_known).count();
    let wip: Vec<&SurveyItem> = items
        .iter()
        .filter(|i| i.is_dirty && i.is_dirty_known)
        .collect();
    summary.wip_surveyed = wip.len();
    summary.wip_attributed = wip.iter().filter(|i| i.session_id.is_some()).count();
    summary.wip_attributed_by_custody = wip
        .iter()
        .filter(|i| i.attribution_source == "custody_record")
        .count();
    summary.wip_attribution_rate = (summary.wip_surveyed > 0)
        .then(|| summary.wip_attributed as f64 / summary.wip_surveyed as f64);
    summary.session_ghosts = items.iter().filter(|i| i.session_unresolvable).count();
}

/// Junction sinks derivable from a census row alone — used when coord has no
/// instruction for the path (so the panel can still show the operator which
/// dirs are links). Only reparse points are listed: INV-W4 requires unlinking
/// exactly these before any recursive delete.
fn census_junctioned_sinks(w: &WorktreeCensus) -> Vec<String> {
    let mut out = Vec::new();
    if w.nm_present && w.nm_is_junction {
        out.push("node_modules".to_string());
    }
    if w.target_present && w.target_is_junction {
        out.push("target".to_string());
    }
    out
}

// ---------------------------------------------------------------------------
// Execute — POST /agent-worktrees/reclaim
// ---------------------------------------------------------------------------

/// Reclaim the requested (or all) currently-reapable worktrees.
///
/// The survey is ALWAYS re-derived server-side: a client id can only ever
/// *narrow* the set coord cleared, never widen it. Every item then re-passes
/// the local guards against live disk (`root_exists`, `git status --porcelain`
/// for G1, and a fresh G6 build probe) immediately before removal, because the
/// survey the operator looked at may be seconds or minutes old.
///
/// That last sentence is now load-bearing rather than defensive: the survey's
/// disk facts come from the cached census snapshot (see [`survey`]), so the
/// candidate list IS minutes old by construction. It proposes; live disk
/// disposes. `coord`'s half of the decision is never cached — `fetch_pull`
/// runs per call ([`PullPolicy::LiveOnly`]).
pub async fn reclaim_now(req: ReclaimRequest) -> Result<ReclaimOutcome, String> {
    // The candidate set comes from the cached census (bounded, always answers);
    // every guard below is then re-run against LIVE disk in `execute_targets`.
    //
    // LiveOnly, never SnapshotFirst: this survey's coord half AUTHORIZES the
    // removals below, and a last-good pull can be up to 600 s old. Plan
    // `2026-11-28-reclaimable-survey-serves-the-reclaim-pollers-last-good-coord-pull`
    // ("Resolved: `reclaim_now` stays live").
    let survey = survey(SurveyQuery::default(), PullPolicy::LiveOnly).await?;
    let requested: Option<Vec<String>> = req
        .ids
        .map(|ids| ids.iter().map(|s| norm_path(s)).collect::<Vec<_>>());

    let mut outcome = ReclaimOutcome {
        dry_run: req.dry_run,
        census_status: survey.census_status,
        census_age_secs: survey.census_age_secs,
        ..Default::default()
    };

    // Ids the caller named that are not reapable → explicit skip, never a
    // silent drop.
    if let Some(ids) = &requested {
        for id in ids {
            let known = survey.items.iter().find(|i| &i.id == id);
            match known {
                Some(i) if i.status == "reapable" => {}
                Some(i) => outcome.skipped.push(SkippedItem {
                    id: id.clone(),
                    worktree_path: i.worktree_path.clone(),
                    reason: i.reason.unwrap_or(SkipReason::NotReapable.as_str()),
                    detail: i
                        .reason_detail
                        .unwrap_or(SkipReason::NotReapable.detail())
                        .to_string(),
                }),
                None => outcome.skipped.push(SkippedItem {
                    id: id.clone(),
                    worktree_path: id.clone(),
                    reason: SkipReason::NotReapable.as_str(),
                    detail: format!(
                        "{} (no such worktree in this device's survey)",
                        SkipReason::NotReapable.detail()
                    ),
                }),
            }
        }
    }

    let targets: Vec<SurveyItem> = survey
        .items
        .into_iter()
        .filter(|i| i.status == "reapable")
        .filter(|i| requested.as_ref().is_none_or(|ids| ids.contains(&i.id)))
        .collect();

    if targets.is_empty() {
        return Ok(outcome);
    }

    // Removal is synchronous git + filesystem work; keep it off the async
    // worker (the starvation class the poller already avoids).
    let dry_run = req.dry_run;
    let executed = spawn_blocking_tracked(move || execute_targets(targets, dry_run))
        .await
        .map_err(|e| format!("on-demand reclaim panicked: {e}"))?;

    outcome.removed.extend(executed.removed);
    outcome.skipped.extend(executed.skipped);
    Ok(outcome)
}

/// Blocking half of [`reclaim_now`]: re-verify the local guards against live
/// disk, then run the shared INV-W4 removal plan.
fn execute_targets(targets: Vec<SurveyItem>, dry_run: bool) -> ReclaimOutcome {
    let mut outcome = ReclaimOutcome {
        dry_run,
        ..Default::default()
    };

    for item in targets {
        let path = PathBuf::from(&item.worktree_path);

        // --- Live re-check of every runner-owned guard --------------------
        // This is why serving the SURVEY from a cached census is safe: the
        // cache only ever proposes CANDIDATES. Every runner-owned guard below
        // is re-evaluated against live disk right here, immediately before the
        // removal — a stale census can never authorize a deletion.
        let exec_dirty = super::dirty::probe_reclaim_dirty(
            &path,
            super::dirty::RECLAIM_DIRTY_PROBE_TIMEOUT,
            "worktree_reclaim: git status --porcelain",
        );
        let facts = CandidateFacts {
            // coord cleared it in the pull we just made (that half is always
            // live — `fetch_pull` is not cached).
            coord_reapable: true,
            coord_block_reason: None,
            // G1 — the authoritative, execution-time dirty check. The
            // VERDICT, not `reclaim::worktree_is_dirty`'s collapsed bool: the
            // refusal this produces is logged, and "uncommitted work in this
            // tree" is as much a fabrication in a log line as it is in the
            // panel when `git status` never answered.
            is_dirty: exec_dirty.as_conservative_bool(),
            is_dirty_known: exec_dirty.is_known(),
            pinned: item.pinned,
            session_live: false,
            // G6 — fresh probe; the survey's value came from the last census.
            building: reclaim::probe_building(&path),
            root_exists: path.exists(),
            coord_unreachable: false,
        };
        if let Decision::Skip(reason) = classify(&facts) {
            info!(
                "agent_worktrees: refusing on-demand reclaim of {} — {}",
                item.worktree_path,
                reason.as_str()
            );
            outcome.skipped.push(SkippedItem {
                id: item.id.clone(),
                worktree_path: item.worktree_path.clone(),
                reason: reason.as_str(),
                detail: reason.detail().to_string(),
            });
            continue;
        }

        // The allocation's OTHER checkouts — live, like every guard above, and
        // only once the target itself passed (each sibling costs a bounded
        // `git status`). Checked before the dry-run branch so a dry run
        // reports the same refusal a real run would make.
        if let Some((sibling, busy)) = reclaim::busy_allocation_sibling(&path) {
            reclaim::log_busy_sibling_skip(&path, &sibling, busy);
            let reason = SkipReason::SiblingBusy;
            outcome.skipped.push(SkippedItem {
                id: item.id.clone(),
                worktree_path: item.worktree_path.clone(),
                reason: reason.as_str(),
                detail: format!(
                    "{} ({} is {})",
                    reason.detail(),
                    sibling.display(),
                    busy.as_str()
                ),
            });
            continue;
        }

        if dry_run {
            outcome.removed.push(RemovedItem {
                id: item.id.clone(),
                worktree_path: item.worktree_path.clone(),
                repo: item.repo.clone(),
                freed_bytes: item.attributable_bytes,
                dry_run: true,
            });
            continue;
        }

        // --- The one removal path -----------------------------------------
        // `remove_armed = true` here is CORRECT and is not the silent-loop
        // arming flag: this branch only runs behind an explicit human button
        // press or an agent call on the loopback API, on a set coord already
        // cleared. `plan_reclaim` still applies its own `is_dirty` and
        // absent-root guards, and still orders every junction unlink BEFORE
        // the recursive removal (INV-W4).
        let instr = ReclaimInstruction {
            worktree_path: item.worktree_path.clone(),
            repo: item.repo.clone(),
            action: ReclaimAction::Remove,
            reason: item
                .coord_reason
                .clone()
                .unwrap_or_else(|| "on-demand".to_string()),
            is_dirty: false,
            junctioned_paths: item.junctioned_paths.clone(),
            retention: None,
            observed_at: None,
            // The cached census row this survey item came from is the
            // incarnation the operator judged; the guard re-reads both live. A
            // census that could not read a value leaves `None`, which skips
            // that comparison (compat fail-open; only a value that WAS
            // recorded and now differs, or is unreadable, refuses).
            head_sha: item.census_head_sha.clone(),
            dir_created_at: item.census_dir_created_at.clone(),
        };
        // Incarnation guard — the same shared helper as `execute_pull` and the
        // backstop.
        if reclaim::check_instruction_incarnation(&path, &instr).is_err() {
            outcome.skipped.push(SkippedItem {
                id: item.id.clone(),
                worktree_path: item.worktree_path.clone(),
                reason: "incarnation_mismatch",
                detail: "directory is not the incarnation the census judged".to_string(),
            });
            continue;
        }
        let steps: Vec<ReclaimStep> = reclaim::plan_reclaim(
            &instr, /* remove_armed */ true, /* root_exists */ true,
        );
        match reclaim::execute_steps(&item.worktree_path, &steps) {
            Ok(()) => {
                info!(
                    "agent_worktrees: reclaimed {} ({} bytes)",
                    item.worktree_path, item.attributable_bytes
                );
                outcome.removed.push(RemovedItem {
                    id: item.id.clone(),
                    worktree_path: item.worktree_path.clone(),
                    repo: item.repo.clone(),
                    freed_bytes: item.attributable_bytes,
                    dry_run: false,
                });
            }
            Err(e) => {
                warn!(
                    "agent_worktrees: reclaim of {} failed: {e}",
                    item.worktree_path
                );
                outcome.skipped.push(SkippedItem {
                    id: item.id.clone(),
                    worktree_path: item.worktree_path.clone(),
                    reason: "error",
                    detail: e,
                });
            }
        }
    }

    outcome
}

/// Convenience for callers holding a `&Path`.
pub fn path_id(p: &Path) -> String {
    norm_path(&p.to_string_lossy())
}

// ---------------------------------------------------------------------------
// Tests — the guard vocabulary is the load-bearing assertion.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// WIP-orphan report — GET /agent-worktrees/wip-orphans
// ---------------------------------------------------------------------------

/// One worktree holding real WIP whose owner is not around any more.
///
/// This is the report the plan asks for by name: *"worktrees whose custody
/// record is stale AND whose session is not live, with each one's WIP summary
/// and a ready-to-run resume line."*
#[derive(Debug, Clone, Serialize)]
pub struct WipOrphan {
    /// Same stable handle as [`SurveyItem::id`].
    pub id: String,
    pub worktree_path: String,
    pub repo: String,
    pub branch: Option<String>,

    /// **Never blank.** `unattributed` when no source spoke;
    /// `unattributed-partial-coord-index` when none spoke over a PARTIAL coord
    /// index; `session <id> (unresolvable)` for a ghost.
    pub session_label: String,
    pub session_id: Option<String>,
    pub session_name: Option<String>,
    pub attribution_source: &'static str,
    pub attribution_confidence: &'static str,
    pub last_seen: Option<String>,
    pub last_seen_age_secs: Option<i64>,
    /// `None` = unknowable, never fabricated as `false`.
    pub owner_live: Option<bool>,
    pub custody_stale: bool,
    pub session_unresolvable: bool,

    /// Why this row is in the report — the exact arm of the predicate that
    /// admitted it. Never a bare "orphan".
    pub orphan_reason: &'static str,

    // --- the WIP summary --------------------------------------------------
    /// One operator-facing sentence about the uncommitted work.
    pub wip_summary: String,
    pub head_sha: Option<String>,
    pub head_age_secs: Option<i64>,
    pub attributable_bytes: u64,
    /// `refs/wip/<session-id>` from the Phase-2 snapshot, when one exists.
    pub wip_ref: Option<String>,
    pub wip_commit: Option<String>,
    /// Verbatim hook state. `captured` is the ONLY value meaning the work is
    /// safely snapshotted.
    pub wip_state: Option<String>,
    pub work_unit_id: Option<String>,
    pub plan_slug: Option<String>,
    /// The session's own statement of what it was doing.
    pub intent: Option<String>,

    // --- the ready-to-run lines -------------------------------------------
    /// `cd <worktree> && CLAUDE_CONFIG_DIR=<root> claude --resume <id>`.
    ///
    /// `None` — never a guess — when the session is a ghost or the account
    /// root is unknown: a `--resume` under the wrong `CLAUDE_CONFIG_DIR`
    /// fails with a message that reads exactly like "that session never
    /// existed", which would send the operator hunting the wrong problem.
    pub resume_command: Option<String>,
    /// How to get the uncommitted work back out of the Phase-2 snapshot.
    /// `None` when nothing was ever captured — and that absence is itself the
    /// finding, not a formatting gap.
    pub recover_wip_command: Option<String>,
    /// Always present: how to SEE what is uncommitted, which works even when
    /// neither command above can be built.
    pub inspect_command: String,
}

/// The orphan report.
#[derive(Debug, Clone, Serialize)]
pub struct WipOrphanReport {
    pub generated_at: String,
    /// `pending` | `fresh` | `stale` — the same census freshness the survey
    /// reports. A `pending` census means this report is UNKNOWN, not empty.
    pub census_status: CensusStatus,
    pub census_taken_at: Option<String>,
    pub census_age_secs: Option<u64>,
    /// Worktrees examined (the survey's own population).
    pub scanned: usize,
    /// Of those, how many the census reports dirty **and says it measured** —
    /// the WIP population. See [`SurveySummary::wip_surveyed`] for why rows
    /// whose dirtiness could not be measured are excluded rather than counted
    /// as WIP.
    pub wip_total: usize,
    /// Of those, how many the census could NOT read at all
    /// ([`SurveyItem::is_dirty_known`] is `false`). Such a row appears in
    /// [`Self::orphans`] with `orphan_reason: "dirtiness-unknown"` **unless
    /// its owner is live**, exactly like every other arm. A non-zero value
    /// means [`Self::wip_total`] is a LOWER BOUND — the report is incomplete,
    /// not empty.
    pub wip_unreadable: usize,
    pub orphans: Vec<WipOrphan>,
    /// Of [`Self::orphans`], how many came in through a MEASURED-work arm
    /// (`unattributed-wip` | `unattributed-partial-coord-index` |
    /// `custody-stale` | `owner-closed` | `owner-liveness-unknown`). A subset of [`Self::wip_total`].
    ///
    /// Published because [`Self::note`] states the report's arithmetic in
    /// prose, and a prose count nobody can check against a field is exactly
    /// the shape the round-3 review found wrong here: `orphans.len()` was
    /// framed as a subset of [`Self::wip_total`] after the
    /// `dirtiness-unknown` arm made it a superset of neither.
    ///
    /// **Invariant:** `orphans_with_measured_wip + orphans_with_unknown_dirtiness
    /// == orphans.len()`, `orphans_with_measured_wip <= wip_total`, and
    /// `orphans_with_unknown_dirtiness <= wip_unreadable`.
    pub orphans_with_measured_wip: usize,
    /// Of [`Self::orphans`], how many came in through the `dirtiness-unknown`
    /// arm — rows that assert NOTHING about uncommitted work. A subset of
    /// [`Self::wip_unreadable`]; see [`Self::orphans_with_measured_wip`].
    pub orphans_with_unknown_dirtiness: usize,
    /// The predicate, spelled out on the wire so nobody has to infer it from
    /// the row count.
    pub predicate: &'static str,
    /// Always present, and explicitly says "not known yet" rather than
    /// implying "nothing is orphaned".
    pub note: String,
    /// How many account roots the resolver walked. `0` ⇒ names and ghosts were
    /// NOT resolved.
    pub session_roots_scanned: usize,
    pub coord_ownership_reachable: bool,
    pub coord_ownership_error: Option<String>,
    /// See [`SurveySummary::coord_ownership_partial`]: `Some` ⇒ the ownership
    /// index was a prefix, so some `orphans` may have an owner coord did not
    /// get to report.
    pub coord_ownership_partial: Option<String>,
}

/// **The orphan predicate.** Stated here, on the wire, and in the doc comment,
/// because a report whose membership rule is implicit is a report nobody can
/// check:
///
/// > the census reports the worktree DIRTY (G1 — real uncommitted WIP,
/// > **or** a tree it could not read at all)
/// > **AND** the owner is not known to be live (`owner_live != Some(true)`)
/// > **AND** either no custody record exists for it, or the record's
/// > `last_seen` is older than [`custody::CUSTODY_STALE_AFTER_SECS`].
///
/// The middle clause is what keeps a live session's dirty tree out of the
/// report; the last clause is what the plan means by "stale". Liveness comes
/// from `last_seen` (or coord's own verdict) and **never** from the record's
/// `pid`, which is `$PPID` in bash's namespace and is not a Win32 pid.
///
/// ## Why `dirtiness-unknown` is an arm and not an omission
///
/// `is_dirty` is a `bool` that fails CLOSED: a tree whose `git status` never
/// answered publishes `true` exactly like a tree full of work
/// ([`census::WorktreeCensus::is_dirty_known`] is the half that tells them
/// apart). Without an arm for it, such a row landed here as
/// `unattributed-wip` — a triage row asserting uncommitted work exists, in a
/// report that renders copy-paste shell commands, on the strength of a probe
/// that returned nothing. Dropping the row instead would be worse: an
/// unreadable tree is stuck refusing reclaim forever and is the one thing an
/// operator most needs to see. So it is IN the report, under its own reason,
/// and excluded from the WIP counters.
pub const WIP_ORPHAN_PREDICATE: &str =
    "(is_dirty OR dirtiness unmeasurable) AND owner_live != true; each row carries the \
     arm that admitted it in `orphan_reason` (dirtiness-unknown | unattributed-wip | \
     unattributed-partial-coord-index | custody-stale | owner-closed | \
     owner-liveness-unknown)";

/// `coord_ownership_partial` is whether the coord ownership index was a
/// PREFIX (the cursor walk over `GET /coord/sessions/worktrees` stopped
/// early). A row with no owner is then `unattributed-partial-coord-index`
/// rather than `unattributed-wip`: its allocation row may sit on a page that
/// was never read, so "nobody owns this" is not established.
fn orphan_reason_for(item: &SurveyItem, coord_ownership_partial: bool) -> Option<&'static str> {
    // The published predicate's first clause, spelled the way
    // [`WIP_ORPHAN_PREDICATE`] states it: `is_dirty` **OR** dirtiness
    // unmeasurable. Testing `is_dirty` alone was VACUOUS-BUT-WRONG — vacuous
    // only because today's single producer derives the bool from
    // `DirtyVerdict::as_conservative_bool()`, which collapses `Unknown` onto
    // `true`. The two fields are independent `pub bool`s on a public struct,
    // so a second producer (or a census that ever stops failing closed) would
    // silently drop every unreadable tree out of the report while the
    // advertised predicate still promised them.
    if !item.is_dirty && item.is_dirty_known {
        return None;
    }
    // A LIVE owner's dirty tree is not an orphan — that is the difference
    // between a triage list and a wall of noise.
    if item.owner_live == Some(true) {
        return None;
    }
    // BEFORE every attribution arm: none of them are true statements about a
    // tree we never read. `is_dirty` is `true` here only because the probe
    // degraded and the bool fails closed — calling that "unattributed WIP"
    // asserts work exists that nobody measured.
    if !item.is_dirty_known {
        return Some("dirtiness-unknown");
    }
    if item.session_id.is_none() {
        if coord_ownership_partial {
            return Some("unattributed-partial-coord-index");
        }
        // Dirty, and NOTHING named an owner. The population the plan exists for.
        return Some("unattributed-wip");
    }
    if item.custody_stale {
        // A custody record exists and has gone quiet. The strongest kind of
        // orphan, because we know exactly whose it was — but note that silence
        // is EVIDENCE, not a death certificate (see `custody::owner_live`).
        return Some("custody-stale");
    }
    // Split deliberately: coord saying `closed` is a KNOWN death, and calling
    // it "unknown" would understate what we actually have. Everything else is
    // a source that carries no liveness statement at all (coord's durable
    // branch binding, or the weak commit trailer) — evidence of a past owner,
    // never a live claim (plan Risk 3).
    if item.owner_live == Some(false) {
        Some("owner-closed")
    } else {
        Some("owner-liveness-unknown")
    }
}

/// Human-readable WIP summary. Deliberately blunt about the un-captured case:
/// `unchanged`, `deferred` and `probe_failed` all mean the work is **only** in
/// the worktree.
fn wip_summary_for(item: &SurveyItem) -> String {
    let bytes = humanize_bytes(item.attributable_bytes);
    // FIRST, because every arm below asserts that uncommitted work exists —
    // and for an unreadable tree nothing established that. The row is still
    // reported (it is stuck, and stuck is the finding), but it says what it
    // actually knows.
    if !item.is_dirty_known {
        return format!(
            "Dirtiness UNKNOWN — `git status --porcelain` did not answer for this tree \
             (timed out, failed to spawn, or exited non-zero against a `.git` that is \
             present or unreadable), so it is reported dirty to fail the G1 gate closed. \
             It may hold uncommitted work or none at all; nothing here measured it. It \
             will keep refusing reclaim ({bytes}) until the tree is readable — run the \
             inspect command below to find out why."
        );
    }
    match item.wip_state.as_deref() {
        Some("captured") => format!(
            "Uncommitted work, snapshotted to {} ({}). Recover it with the command below.",
            item.wip_ref.as_deref().unwrap_or("refs/wip/<session>"),
            bytes
        ),
        Some(other) => format!(
            "Uncommitted work, NOT snapshotted (custody hook last reported '{other}'). It \
             exists ONLY in this worktree ({bytes})."
        ),
        None => format!(
            "Uncommitted work with no custody record at all — it exists ONLY in this \
             worktree ({bytes}), and nothing has captured it."
        ),
    }
}

fn humanize_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// Build the orphan report from an already-assembled survey. PURE, so the
/// predicate and the rendered commands are unit-testable without a disk walk
/// or coord.
pub fn build_wip_orphans(survey: &Survey, now: chrono::DateTime<chrono::Utc>) -> WipOrphanReport {
    // MEASURED dirty only — see `SurveySummary::wip_surveyed`. The rows whose
    // dirtiness could not be established are counted separately so the report
    // never presents "we could not read it" as "it holds work".
    let wip_total = survey
        .items
        .iter()
        .filter(|i| i.is_dirty && i.is_dirty_known)
        .count();
    let wip_unreadable = survey.items.iter().filter(|i| !i.is_dirty_known).count();
    let ownership_partial = survey.summary.coord_ownership_partial.is_some();
    let mut orphans: Vec<WipOrphan> = survey
        .items
        .iter()
        .filter_map(|item| {
            let orphan_reason = orphan_reason_for(item, ownership_partial)?;
            // Both lines are COPY-PASTED INTO A SHELL, and every input comes
            // from a file a shell script in another repo writes (or from a
            // commit trailer any author controls). A token that cannot be
            // rendered safely yields NO line — the same omit-never-guess rule
            // the unknown-account-root case already follows.
            let quoted_path = custody::shell_quote_path(&item.worktree_path);
            // GATE ON THE MEASUREMENT, for every command that acts on the
            // tree's CONTENTS. A `dirtiness-unknown` row is here because
            // `git status --porcelain` did not answer; `git stash apply`
            // fails for the identical reason, and `claude --resume` drops an
            // agent into a tree whose git is wedged or whose mount is dead.
            // The row's own `wip_summary` says nothing measured any work
            // here, so rendering a recover-your-WIP line beside it is the
            // aggregate defect `census::WorktreeCensus::is_dirty_known` was
            // added to stop, one row down. `inspect_command` below is
            // DELIBERATELY still offered: it is the one line that answers the
            // question the row is actually asking.
            let dirtiness_measured = item.is_dirty_known;
            // The shared resume line (`session_ledger::resume_command_for`):
            // `None` for a ghost, or an id whose account root we could not
            // establish — NEVER guessed, see the field docs.
            let resume_command = match item.session_id.as_deref() {
                Some(id) if dirtiness_measured && quoted_path.is_some() => {
                    crate::session::session_ledger::resume_command_for(
                        // Claude Code by name: `config_dir` is set only when
                        // this id's transcript was found under a Claude Code
                        // account root, and no line renders without it.
                        qontinui_runner_lib::cli_profile::claude::ID,
                        Some(&item.worktree_path),
                        item.config_dir.as_deref(),
                        id,
                    )
                }
                _ => None,
            };
            // GATED ON `captured`, not on the commit merely existing. A record
            // whose CURRENT turn reported `probe_failed` / `unchanged` /
            // `deferred` can still carry a `wip_commit` from an EARLIER turn;
            // handing the operator `stash apply <stale-commit>` would splice
            // old content over the live tree — while the row's own summary
            // says the work "exists ONLY in this worktree". Contradicting
            // ourselves in the direction of data loss is the one thing this
            // surface must never do.
            let recover_wip_command = (dirtiness_measured
                && custody::wip_state_is_captured(item.wip_state.as_deref()))
            .then(
                || match (item.wip_commit.as_deref(), quoted_path.as_deref()) {
                    (Some(c), Some(path)) if custody::is_shell_safe_token(c) => {
                        Some(format!("git -C \"{path}\" stash apply {c}"))
                    }
                    _ => None,
                },
            )
            .flatten();
            Some(WipOrphan {
                id: item.id.clone(),
                worktree_path: item.worktree_path.clone(),
                repo: item.repo.clone(),
                branch: item.branch.clone(),
                session_label: item.session_label.clone(),
                session_id: item.session_id.clone(),
                session_name: item.session_name.clone(),
                attribution_source: item.attribution_source,
                attribution_confidence: item.attribution_confidence,
                last_seen: item.last_seen.clone(),
                last_seen_age_secs: item.last_seen_age_secs,
                owner_live: item.owner_live,
                custody_stale: item.custody_stale,
                session_unresolvable: item.session_unresolvable,
                orphan_reason,
                wip_summary: wip_summary_for(item),
                head_sha: item.head_sha.clone(),
                head_age_secs: item.head_age_secs,
                attributable_bytes: item.attributable_bytes,
                wip_ref: item.wip_ref.clone(),
                wip_commit: item.wip_commit.clone(),
                wip_state: item.wip_state.clone(),
                work_unit_id: item.work_unit_id.clone(),
                plan_slug: item.plan_slug.clone(),
                intent: item.intent.clone(),
                resume_command,
                recover_wip_command,
                inspect_command: quoted_path
                    .as_deref()
                    .map(|p| format!("git -C \"{p}\" status --porcelain"))
                    // A path we cannot render safely is stated, not silently
                    // rendered into a broken command.
                    .unwrap_or_else(|| {
                        format!(
                            "(no safe shell rendering for this path: {})",
                            item.worktree_path
                        )
                    }),
            })
        })
        .collect();

    // Oldest silence first — that is the order an operator triages in.
    orphans.sort_by(|a, b| {
        b.last_seen_age_secs
            .unwrap_or(i64::MAX)
            .cmp(&a.last_seen_age_secs.unwrap_or(i64::MAX))
            .then(b.attributable_bytes.cmp(&a.attributable_bytes))
            .then(a.id.cmp(&b.id))
    });

    // The report's two populations, counted from the rows themselves. The
    // note below states the arithmetic in prose and MUST NOT frame one as a
    // subset of the other: before the `dirtiness-unknown` arm existed,
    // `orphans ⊆ dirty-and-measured` was structurally true and the old
    // sentence ("N reported ... out of M that hold measured work") was sound.
    // The arm broke it — `orphans.len()` counts rows the WIP denominator
    // deliberately excludes — so a fixture with one unreadable tree rendered
    // "1 row(s) reported ... out of 0 that hold measured work". That is the
    // aggregate form of the very fabrication `census::WorktreeCensus::
    // is_dirty_known` exists to stop. Each count is now stated against the
    // population it is actually drawn from.
    let orphans_with_unknown_dirtiness = orphans
        .iter()
        .filter(|o| o.orphan_reason == "dirtiness-unknown")
        .count();
    let orphans_with_measured_wip = orphans.len() - orphans_with_unknown_dirtiness;

    let mut note = match survey.census_status {
        CensusStatus::Pending => "No disk snapshot yet — this is NOT 'nothing is orphaned', \
             it is 'not known yet'."
            .to_string(),
        _ => format!(
            "{} row(s) reported = {} of {} worktree(s) holding MEASURED uncommitted work \
             whose owner is not live{}. {}",
            orphans.len(),
            orphans_with_measured_wip,
            wip_total,
            if wip_unreadable == 0 {
                String::new()
            } else {
                format!(
                    ", plus {orphans_with_unknown_dirtiness} of {wip_unreadable} whose \
                     dirtiness could NOT be measured at all (`orphan_reason: \
                     dirtiness-unknown`) — nothing measured work in those, so the WIP count \
                     is a lower bound, not an all-clear"
                )
            },
            if survey.summary.session_roots_scanned == 0 {
                "Session names were NOT resolved (no account root was readable), so every \
                 name here is missing for that reason, not because the session is a ghost."
            } else {
                "Liveness is keyed on the custody record's last_seen, never on its pid."
            }
        ),
    };
    if let Some(p) = &survey.summary.coord_ownership_partial {
        note.push_str(&format!(
            " The coord ownership index was PARTIAL ({p}), so a row here may have an owner \
             coord did not get to report."
        ));
    }

    WipOrphanReport {
        generated_at: now.to_rfc3339(),
        census_status: survey.census_status,
        census_taken_at: survey.census_taken_at.clone(),
        census_age_secs: survey.census_age_secs,
        scanned: survey.items.len(),
        wip_total,
        wip_unreadable,
        orphans,
        orphans_with_measured_wip,
        orphans_with_unknown_dirtiness,
        predicate: WIP_ORPHAN_PREDICATE,
        note,
        session_roots_scanned: survey.summary.session_roots_scanned,
        coord_ownership_reachable: survey.summary.coord_ownership_reachable,
        coord_ownership_error: survey.summary.coord_ownership_error.clone(),
        coord_ownership_partial: survey.summary.coord_ownership_partial.clone(),
    }
}

/// `GET /agent-worktrees/wip-orphans` — the report, from a survey whose coord
/// half is snapshot-first ([`PullPolicy::SnapshotFirst`]). It is a read-only
/// report that authorizes nothing, so a last-good pull is enough.
pub async fn wip_orphans(query: SurveyQuery) -> Result<WipOrphanReport, String> {
    let s = survey(query, PullPolicy::SnapshotFirst).await?;
    Ok(build_wip_orphans(&s, chrono::Utc::now()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A clean, coord-cleared, unpinned, idle worktree — the only shape that
    /// may be reclaimed.
    fn clean_cleared() -> CandidateFacts {
        CandidateFacts {
            coord_reapable: true,
            coord_block_reason: None,
            is_dirty: false,
            is_dirty_known: true,
            pinned: false,
            session_live: false,
            building: false,
            root_exists: true,
            coord_unreachable: false,
        }
    }

    #[test]
    fn coord_reapable_clean_item_is_accepted() {
        assert_eq!(classify(&clean_cleared()), Decision::Reap);
    }

    #[test]
    fn dirty_item_is_refused_with_dirty_reason() {
        let f = CandidateFacts {
            is_dirty: true,
            ..clean_cleared()
        };
        assert_eq!(classify(&f), Decision::Skip(SkipReason::Dirty));
        assert_eq!(SkipReason::Dirty.as_str(), "dirty");
    }

    #[test]
    fn pinned_item_is_refused_with_pinned_reason() {
        let f = CandidateFacts {
            pinned: true,
            ..clean_cleared()
        };
        assert_eq!(classify(&f), Decision::Skip(SkipReason::Pinned));
        assert_eq!(SkipReason::Pinned.as_str(), "pinned");
    }

    #[test]
    fn session_live_item_is_refused_with_session_live_reason() {
        let f = CandidateFacts {
            session_live: true,
            ..clean_cleared()
        };
        assert_eq!(classify(&f), Decision::Skip(SkipReason::SessionLive));
        assert_eq!(SkipReason::SessionLive.as_str(), "session-live");
    }

    #[test]
    fn build_in_flight_item_is_refused_with_building_reason() {
        // G6 — the runner-only guard coord's cleared set cannot account for.
        let f = CandidateFacts {
            building: true,
            ..clean_cleared()
        };
        assert_eq!(classify(&f), Decision::Skip(SkipReason::Building));
        assert_eq!(SkipReason::Building.as_str(), "building");
    }

    #[test]
    fn coord_clearance_never_overrides_a_runner_guard() {
        // The whole point of keeping BOTH layers: coord said yes, the runner
        // says no, and the runner wins — for every runner-owned guard.
        for (mutate, expected) in [
            (
                CandidateFacts {
                    is_dirty: true,
                    ..clean_cleared()
                },
                SkipReason::Dirty,
            ),
            (
                CandidateFacts {
                    pinned: true,
                    ..clean_cleared()
                },
                SkipReason::Pinned,
            ),
            (
                CandidateFacts {
                    session_live: true,
                    ..clean_cleared()
                },
                SkipReason::SessionLive,
            ),
            (
                CandidateFacts {
                    building: true,
                    ..clean_cleared()
                },
                SkipReason::Building,
            ),
            (
                CandidateFacts {
                    root_exists: false,
                    ..clean_cleared()
                },
                SkipReason::Absent,
            ),
        ] {
            assert!(mutate.coord_reapable, "coord cleared it");
            assert_eq!(classify(&mutate), Decision::Skip(expected));
        }
    }

    #[test]
    fn dirty_outranks_every_other_guard() {
        // G1 is inviolable and reported FIRST, so the operator always sees
        // "commit your work" rather than a lesser reason.
        let f = CandidateFacts {
            is_dirty: true,
            pinned: true,
            session_live: true,
            building: true,
            ..clean_cleared()
        };
        assert_eq!(classify(&f), Decision::Skip(SkipReason::Dirty));
    }

    #[test]
    fn uncleared_item_is_refused_with_coords_reason() {
        for (token, expected) in [
            ("not_landed", SkipReason::NotLanded),
            ("other_live_reference", SkipReason::SessionLive),
            ("serialize_claim_active", SkipReason::MainMerge),
            ("grace_pending", SkipReason::Grace),
            ("not_a_candidate", SkipReason::NotACandidate),
            ("dirty", SkipReason::Dirty),
            ("pinned", SkipReason::Pinned),
            ("stale_census", SkipReason::StaleCensus),
            (
                "undeclared_not_removable",
                SkipReason::UndeclaredNotRemovable,
            ),
            (
                "landed_idle_not_removable",
                SkipReason::LandedIdleNotRemovable,
            ),
            ("something-new", SkipReason::NotCleared),
        ] {
            assert_eq!(SkipReason::from_coord_token(token), expected, "{token}");
        }
        let f = CandidateFacts {
            coord_reapable: false,
            coord_block_reason: Some(SkipReason::NotLanded),
            ..clean_cleared()
        };
        assert_eq!(classify(&f), Decision::Skip(SkipReason::NotLanded));
    }

    #[test]
    fn uncleared_without_a_reason_is_not_cleared_not_reapable() {
        // Today's coord ships only its cleared set, so an unlisted worktree
        // has no typed reason. It must read as an honest UNKNOWN, never as
        // "safe".
        let f = CandidateFacts {
            coord_reapable: false,
            coord_block_reason: None,
            ..clean_cleared()
        };
        assert_eq!(classify(&f), Decision::Skip(SkipReason::NotCleared));
    }

    #[test]
    fn coord_unreachable_blocks_everything() {
        let f = CandidateFacts {
            coord_reapable: false,
            coord_unreachable: true,
            ..clean_cleared()
        };
        assert_eq!(classify(&f), Decision::Skip(SkipReason::CoordUnreachable));
    }

    #[test]
    fn norm_path_is_separator_and_case_insensitive() {
        assert_eq!(
            norm_path("D:\\qontinui-root\\Qontinui-Runner-wt-foo\\"),
            "d:/qontinui-root/qontinui-runner-wt-foo"
        );
        assert_eq!(
            norm_path("D:/qontinui-root/qontinui-runner-wt-foo"),
            norm_path("d:\\qontinui-root\\qontinui-runner-wt-foo")
        );
    }

    /// The Phase-3 attribution half of a `SurveyItem` in its honest-empty
    /// shape, so a test that is not about attribution does not have to spell
    /// fifteen `None`s. Note `session_label` is the LITERAL `"unattributed"`,
    /// never `""` — that is the invariant, not a convenience.
    fn unattributed_item_fields() -> SurveyItem {
        SurveyItem {
            id: String::new(),
            worktree_path: String::new(),
            repo: String::new(),
            branch: None,
            status: "blocked",
            reason: None,
            reason_detail: None,
            is_dirty: false,
            is_dirty_known: true,
            building: false,
            pinned: false,
            landed_in_main: None,
            attributable_bytes: 0,
            junctioned_paths: Vec::new(),
            census_head_sha: None,
            census_dir_created_at: None,
            coord_reason: None,
            session_label: "unattributed".to_string(),
            session_id: None,
            session_name: None,
            attribution_source: "none",
            attribution_confidence: "none",
            last_seen: None,
            last_seen_age_secs: None,
            owner_live: None,
            custody_stale: false,
            session_unresolvable: false,
            work_unit_id: None,
            plan_slug: None,
            wip_ref: None,
            wip_commit: None,
            wip_state: None,
            intent: None,
            config_dir: None,
            head_sha: None,
            head_age_secs: None,
        }
    }

    fn census_row(path: &str, dirty: bool, building: Option<bool>) -> WorktreeCensus {
        WorktreeCensus {
            repo: "qontinui-runner".to_string(),
            path: path.to_string(),
            branch: Some("feat/x".to_string()),
            head_sha: None,
            head_age_secs: None,
            is_dirty: dirty,
            is_dirty_known: true,
            nm_present: true,
            nm_is_junction: true,
            nm_bytes: 0,
            nm_exclusive_bytes: Some(0),
            target_present: true,
            target_is_junction: false,
            target_bytes: 4096,
            target_exclusive_bytes: Some(4096),
            build_target_dir: None,
            build_slot: None,
            build_target_volume_path: None,
            worktree_volume_path: None,
            last_access_mtime: None,
            dir_created_at: None,
            attributable_bytes: 4096,
            landed_in_main: Some(true),
            building,
            canonical_current_branch: None,
            canonical_is_dirty: None,
            canonical_base_divergence: None,
            custody_session_id: None,
            custody_session_name: None,
            custody_last_seen: None,
            custody_last_seen_epoch: None,
            custody_work_unit_id: None,
            custody_plan_slug: None,
            custody_intent: None,
            custody_wip_ref: None,
            custody_wip_commit: None,
            custody_wip_state: None,
            custody_occupants: None,
            head_session_id: None,
            head_session_name: None,
        }
    }

    fn pull_with(instructions: Vec<ReclaimInstruction>) -> ReclaimPull {
        serde_json::from_value(serde_json::json!({
            "remove_armed": false,
            "instructions": instructions
                .iter()
                .map(|i| serde_json::json!({
                    "worktree_path": i.worktree_path,
                    "repo": i.repo,
                    "action": "remove",
                    "reason": i.reason,
                    "is_dirty": i.is_dirty,
                    "junctioned_paths": i.junctioned_paths,
                }))
                .collect::<Vec<_>>(),
        }))
        .expect("pull fixture parses")
    }

    fn instruction(path: &str) -> ReclaimInstruction {
        ReclaimInstruction {
            worktree_path: path.to_string(),
            repo: "qontinui-runner".to_string(),
            action: ReclaimAction::Remove,
            reason: "worktree:lifecycle:pr_merged".to_string(),
            is_dirty: false,
            junctioned_paths: vec!["node_modules".to_string()],
            retention: None,
            observed_at: None,
            head_sha: None,
            dir_created_at: None,
        }
    }

    #[test]
    fn survey_marks_cleared_clean_worktree_reapable() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/qontinui-runner-wt-a";
        let pull = pull_with(vec![instruction(wt)]);
        let (items, canonical) = build_survey_items(
            &[census_row(wt, false, Some(false))],
            Some(&pull),
            &SessionDirectory::empty(),
            None,
            0,
        );
        assert_eq!(canonical, 0);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].status, "reapable");
        assert_eq!(items[0].reason, None);
        assert_eq!(
            items[0].coord_reason.as_deref(),
            Some("worktree:lifecycle:pr_merged")
        );
        // Junction sinks come from coord's instruction (INV-W4 input).
        assert_eq!(items[0].junctioned_paths, vec!["node_modules".to_string()]);
    }

    #[test]
    fn survey_blocks_a_building_worktree_coord_cleared() {
        let _amb = crate::test_env::isolated_ambient();
        // The G6 case: coord cleared it (it cannot see builds), the runner
        // refuses it and SAYS SO.
        let wt = "D:/qontinui-root/qontinui-runner-wt-b";
        let pull = pull_with(vec![instruction(wt)]);
        let (items, _) = build_survey_items(
            &[census_row(wt, false, Some(true))],
            Some(&pull),
            &SessionDirectory::empty(),
            None,
            0,
        );
        assert_eq!(items[0].status, "blocked");
        assert_eq!(items[0].reason, Some("building"));
        assert!(items[0].reason_detail.unwrap().contains("build"));
    }

    #[test]
    fn survey_blocks_a_dirty_worktree_coord_cleared() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/qontinui-runner-wt-c";
        let pull = pull_with(vec![instruction(wt)]);
        let (items, _) = build_survey_items(
            &[census_row(wt, true, Some(false))],
            Some(&pull),
            &SessionDirectory::empty(),
            None,
            0,
        );
        assert_eq!(items[0].status, "blocked");
        assert_eq!(items[0].reason, Some("dirty"));
    }

    #[test]
    fn survey_blocks_everything_when_coord_is_unreachable() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/qontinui-runner-wt-d";
        let (items, _) = build_survey_items(
            &[census_row(wt, false, Some(false))],
            None,
            &SessionDirectory::empty(),
            None,
            0,
        );
        assert_eq!(items[0].status, "blocked");
        assert_eq!(items[0].reason, Some("coord-unreachable"));
    }

    #[test]
    fn survey_blocks_a_pinned_worktree_from_coords_blocked_list() {
        let _amb = crate::test_env::isolated_ambient();
        // Forward-compat: once coord ships Phase-1 `blocked`, a pinned entry
        // renders as `pinned`, not as an opaque "not cleared".
        let wt = "D:/qontinui-root/qontinui-runner-wt-e";
        let pull: ReclaimPull = serde_json::from_value(serde_json::json!({
            "instructions": [],
            "blocked": [{
                "worktree_path": wt,
                "repo": "qontinui-runner",
                "reason": "not_a_candidate",
                "retention": "pinned",
            }],
        }))
        .unwrap();
        let (items, _) = build_survey_items(
            &[census_row(wt, false, Some(false))],
            Some(&pull),
            &SessionDirectory::empty(),
            None,
            0,
        );
        assert_eq!(items[0].status, "blocked");
        assert_eq!(items[0].reason, Some("pinned"));
        assert!(items[0].pinned);
    }

    #[test]
    fn survey_surfaces_coord_defer_reasons_when_present() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/qontinui-runner-wt-f";
        let pull: ReclaimPull = serde_json::from_value(serde_json::json!({
            "instructions": [],
            "blocked": [{
                "worktree_path": wt,
                "repo": "qontinui-runner",
                "reason": "other_live_reference",
            }],
        }))
        .unwrap();
        let (items, _) = build_survey_items(
            &[census_row(wt, false, Some(false))],
            Some(&pull),
            &SessionDirectory::empty(),
            None,
            0,
        );
        assert_eq!(items[0].status, "blocked");
        assert_eq!(items[0].reason, Some("session-live"));
    }

    #[test]
    fn survey_sorts_reapable_first_then_biggest() {
        let _amb = crate::test_env::isolated_ambient();
        let a = "D:/qontinui-root/qontinui-runner-wt-small";
        let b = "D:/qontinui-root/qontinui-runner-wt-big";
        let blocked = "D:/qontinui-root/qontinui-runner-wt-dirty";
        let pull = pull_with(vec![instruction(a), instruction(b)]);
        let mut small = census_row(a, false, Some(false));
        small.attributable_bytes = 10;
        let mut big = census_row(b, false, Some(false));
        big.attributable_bytes = 1000;
        let dirty = census_row(blocked, true, Some(false));
        let (items, _) = build_survey_items(
            &[small, dirty, big],
            Some(&pull),
            &SessionDirectory::empty(),
            None,
            0,
        );
        assert_eq!(items[0].worktree_path, b);
        assert_eq!(items[1].worktree_path, a);
        assert_eq!(items[2].status, "blocked");
    }

    #[test]
    fn survey_excludes_canonical_checkouts_and_counts_them() {
        let _amb = crate::test_env::isolated_ambient();
        let canonical = default_canonical_path("qontinui-runner").unwrap();
        let canonical_str = canonical.to_string_lossy().to_string();
        let wt = "D:/qontinui-root/qontinui-runner-wt-g";
        let (items, excluded) = build_survey_items(
            &[
                census_row(&canonical_str, false, Some(false)),
                census_row(wt, false, Some(false)),
            ],
            None,
            &SessionDirectory::empty(),
            None,
            0,
        );
        assert_eq!(excluded, 1, "the canonical checkout must be filtered out");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].worktree_path, wt);
    }

    // -----------------------------------------------------------------
    // The canonical-checkout guard's two non-happy dispositions. Both
    // became reachable in slice 1 Phase 3, when the workspace root stopped
    // being a hardcoded literal that answered identically on every boot.
    // A wrong answer here puts a canonical checkout on the reclaim
    // candidate list, so each arm gets its own assertion.
    // -----------------------------------------------------------------

    /// An underivable canonical path is UNKNOWN, not "no". The safe answer for
    /// a deletion filter is to exclude the row.
    #[test]
    fn canonical_guard_excludes_the_row_when_the_path_cannot_be_derived() {
        assert!(
            is_canonical_checkout_decision(false, None, "D:/qontinui-root/qontinui-runner"),
            "an unresolvable workspace root must never expose a row as reclaimable"
        );
    }

    /// The regression this guard's structural arm exists for: the census row was
    /// taken under one root and the survey reads it under another, so the
    /// root-derived comparison misses a checkout that is genuinely canonical.
    #[test]
    fn canonical_guard_survives_a_root_that_moved_between_census_and_survey() {
        let taken_under = "D:/qontinui-root/qontinui-runner";
        let derived_now = PathBuf::from("E:/elsewhere/qontinui-runner");

        // Root-derived alone: the mismatch reads as "not canonical" — the row
        // would enter the candidate list.
        assert!(!is_canonical_checkout_decision(
            false,
            Some(&derived_now),
            taken_under
        ));

        // The structural verdict (`.git` is a DIRECTORY under a `qontinui-*`
        // name) is root-independent, so it rescues exactly that case.
        assert!(is_canonical_checkout_decision(
            true,
            Some(&derived_now),
            taken_under
        ));
    }

    /// The ordinary path still works, and separator/case differences between the
    /// census row and the derived path do not defeat it.
    #[test]
    fn canonical_guard_matches_the_derived_path_across_separator_and_case() {
        let derived = PathBuf::from("D:\\qontinui-root\\Qontinui-Runner");
        assert!(is_canonical_checkout_decision(
            false,
            Some(&derived),
            "d:/qontinui-root/qontinui-runner"
        ));
    }

    // -----------------------------------------------------------------
    // Census-cache regression tests — the ship-blocking hang this fixes.
    //
    // `survey()` used to call `census::build_census` inline on every
    // request. On a real machine that walk is MINUTES (~400 worktrees ×
    // ~10 git spawns + recursive sizing), so `GET
    // /agent-worktrees/reclaimable` hung indefinitely. These lock in the
    // two properties that fix it: the survey reads a CACHED snapshot and
    // never starts a walk, and it always answers even with no snapshot.
    // -----------------------------------------------------------------

    fn census_req(rows: Vec<WorktreeCensus>) -> census::WorktreeCensusReq {
        census::WorktreeCensusReq {
            device_id: Uuid::nil(),
            tenant_id: None,
            volumes: Vec::new(),
            worktrees: rows,
            cargo_locks: None,
            temp_volumes: None,
        }
    }

    /// A snapshot taken exactly `age` before `now` — exact, so the rendered
    /// "as of" label is deterministic.
    fn snapshot_of(
        rows: Vec<WorktreeCensus>,
        now: chrono::DateTime<chrono::Utc>,
        age: chrono::Duration,
    ) -> CensusSnapshot {
        CensusSnapshot {
            req: std::sync::Arc::new(census_req(rows)),
            taken_at: now - age,
            build_ms: 802_431,
        }
    }

    #[tokio::test]
    async fn survey_reads_the_cached_census_and_never_starts_a_walk() {
        let _amb = crate::test_env::isolated_ambient();
        let _pull_lock = reclaim::LAST_GOOD_PULL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reclaim::reset_last_good_pull_for_test();
        // Publish a snapshot the way the periodic census task would…
        let wt = "D:/qontinui-root/qontinui-runner-wt-cached";
        census::publish_census_for_test(census_req(vec![census_row(wt, false, Some(false))]));

        let walks_before = census::census_builds_started();
        let started = std::time::Instant::now();
        let s = survey(SurveyQuery::default(), PullPolicy::LiveOnly)
            .await
            .expect("survey must always answer");
        let elapsed = started.elapsed();

        // …and the survey must SERVE it without rebuilding the census.
        assert_eq!(
            census::census_builds_started(),
            walks_before,
            "the survey must not trigger a census walk — that is the hang"
        );
        // Bounded: coord's pull is capped at 15s, the snapshot wait at 10s,
        // and they run concurrently.
        assert!(
            elapsed < std::time::Duration::from_secs(25),
            "survey took {elapsed:?} — it must answer promptly"
        );
        assert_ne!(s.census_status, CensusStatus::Pending);
        assert!(s.census_taken_at.is_some());
        assert!(s.census_age_secs.is_some());
        assert!(s.items.iter().any(|i| i.worktree_path == wt));
    }

    #[tokio::test]
    async fn bounded_wait_returns_even_when_no_snapshot_ever_arrives() {
        // A snapshot strictly newer than "now + 1h" can never arrive, so this
        // exercises the pure timeout arm deterministically.
        let unreachable = chrono::Utc::now() + chrono::Duration::hours(1);
        let started = std::time::Instant::now();
        let got =
            census::wait_for_census_after(Some(unreachable), Duration::from_millis(150)).await;
        let elapsed = started.elapsed();
        assert!(got.is_none(), "no such snapshot can exist");
        assert!(
            elapsed < Duration::from_secs(3),
            "the wait must be bounded, took {elapsed:?}"
        );
    }

    #[test]
    fn cold_start_without_a_snapshot_is_pending_and_says_so() {
        // The endpoint must ALWAYS answer — and an empty list before the first
        // walk must read as "not known yet", never as "nothing to clean up".
        let s = assemble_survey(
            None,
            None,
            None,
            None,
            true,
            None,
            chrono::Utc::now(),
            &SessionDirectory::empty(),
            None,
            None,
        );
        assert_eq!(s.census_status, CensusStatus::Pending);
        assert!(s.items.is_empty());
        assert_eq!(s.summary.reapable, 0);
        assert!(s.census_taken_at.is_none());
        assert!(s.census_age_secs.is_none());
        assert!(s.census_refreshing);
        assert!(
            s.census_note.contains("not known yet"),
            "the note must not imply an empty disk: {}",
            s.census_note
        );
    }

    fn volume_sample(
        age: chrono::Duration,
        now: chrono::DateTime<chrono::Utc>,
    ) -> census::VolumeSample {
        census::VolumeSample {
            volumes: vec![
                census::VolumeReport {
                    volume: "C:".to_string(),
                    drive_letter: Some("C:".to_string()),
                    total_bytes: 1_000,
                    free_bytes: 400,
                    removable: false,
                    read_only: false,
                    inodes: Default::default(),
                },
                census::VolumeReport {
                    volume: "D:".to_string(),
                    drive_letter: Some("D:".to_string()),
                    total_bytes: 4_000,
                    free_bytes: 93,
                    removable: false,
                    read_only: false,
                    inodes: Default::default(),
                },
            ],
            taken_at: now - age,
        }
    }

    /// INV-D1, the central rule: measurement is never gated on the conditions
    /// that gate deletion. A cold start — no census, nothing known about what
    /// is reclaimable — must STILL answer "how much disk is left".
    #[test]
    fn a_cold_start_census_still_answers_the_free_space_question() {
        let now = chrono::Utc::now();
        let sample = volume_sample(chrono::Duration::seconds(30), now);

        let s = assemble_survey(
            None,
            None,
            None,
            None,
            true,
            Some(&sample),
            now,
            &SessionDirectory::empty(),
            None,
            None,
        );

        // The reclaim half is honestly unknown…
        assert_eq!(s.census_status, CensusStatus::Pending);
        assert!(s.items.is_empty());
        // …and the disk half answers anyway.
        assert_eq!(s.summary.volumes_status, CensusStatus::Fresh);
        assert_eq!(s.summary.volumes.len(), 2);
        assert_eq!(s.summary.free_bytes_total, Some(493));
        assert_eq!(s.summary.total_bytes_total, Some(5_000));
        assert_eq!(s.summary.volumes_age_secs, Some(30));
        assert!(s.summary.volumes_observed_at.is_some());
        assert!(
            s.summary.volumes_note.contains("2 volumes"),
            "{}",
            s.summary.volumes_note
        );
    }

    /// No sample yet must read as UNKNOWN — never as a machine with zero free
    /// bytes, and never as one with nothing to report.
    #[test]
    fn an_unsampled_volume_reading_is_unknown_never_a_fabricated_zero() {
        let now = chrono::Utc::now();
        let s = assemble_survey(
            None,
            None,
            None,
            None,
            false,
            None,
            now,
            &SessionDirectory::empty(),
            None,
            None,
        );

        assert_eq!(s.summary.volumes_status, CensusStatus::Pending);
        assert!(s.summary.volumes.is_empty());
        assert_eq!(
            s.summary.free_bytes_total, None,
            "absent free space must be None, never Some(0)"
        );
        assert_eq!(s.summary.total_bytes_total, None);
        assert_eq!(s.summary.volumes_age_secs, None);
        assert_eq!(s.summary.volumes_observed_at, None);
        assert!(
            s.summary.volumes_note.contains("UNKNOWN"),
            "the note must say the reading is unknown: {}",
            s.summary.volumes_note
        );
    }

    /// A sample older than the publisher's cadence is still SHOWN — flagged,
    /// not hidden, and not silently rendered as current.
    #[test]
    fn a_stale_volume_sample_is_flagged_and_still_shown() {
        let now = chrono::Utc::now();
        let sample = volume_sample(chrono::Duration::seconds(1_800), now);
        let s = assemble_survey(
            None,
            None,
            None,
            None,
            false,
            Some(&sample),
            now,
            &SessionDirectory::empty(),
            None,
            None,
        );

        assert_eq!(s.summary.volumes_status, CensusStatus::Stale);
        assert_eq!(
            s.summary.volumes.len(),
            2,
            "stale data is flagged, not hidden"
        );
        assert_eq!(s.summary.free_bytes_total, Some(493));
        assert!(
            s.summary.volumes_note.contains("stale"),
            "{}",
            s.summary.volumes_note
        );
    }

    /// The two freshness clocks are INDEPENDENT: an hours-old census walk
    /// alongside a 30s-old volume sample is the normal steady state after
    /// Phase 1, and conflating them is the defect Phase 1 removes.
    #[test]
    fn the_volume_clock_is_independent_of_the_census_clock() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/qontinui-runner-wt-clocks";
        let now = chrono::Utc::now();
        let old_census = snapshot_of(
            vec![census_row(wt, false, Some(false))],
            now,
            chrono::Duration::seconds(7_200),
        );
        let fresh_volumes = volume_sample(chrono::Duration::seconds(15), now);

        let s = assemble_survey(
            Some(&old_census),
            None,
            None,
            None,
            false,
            Some(&fresh_volumes),
            now,
            &SessionDirectory::empty(),
            None,
            None,
        );
        assert_eq!(s.census_status, CensusStatus::Stale);
        assert_eq!(s.census_age_secs, Some(7_200));
        assert_eq!(s.summary.volumes_status, CensusStatus::Fresh);
        assert_eq!(s.summary.volumes_age_secs, Some(15));
    }

    #[test]
    fn survey_reports_snapshot_age_and_flags_a_stale_one() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/qontinui-runner-wt-aged";
        let now = chrono::Utc::now();

        let fresh = snapshot_of(
            vec![census_row(wt, false, Some(false))],
            now,
            chrono::Duration::seconds(120),
        );
        let s = assemble_survey(
            Some(&fresh),
            None,
            None,
            None,
            false,
            None,
            now,
            &SessionDirectory::empty(),
            None,
            None,
        );
        assert_eq!(s.census_status, CensusStatus::Fresh);
        assert_eq!(s.census_age_secs, Some(120));
        assert!(s.census_note.contains("2m 0s ago"), "{}", s.census_note);
        assert_eq!(s.census_build_ms, Some(802_431));

        let old = snapshot_of(
            vec![census_row(wt, false, Some(false))],
            now,
            chrono::Duration::seconds(1800),
        );
        let s = assemble_survey(
            Some(&old),
            None,
            None,
            None,
            false,
            None,
            now,
            &SessionDirectory::empty(),
            None,
            None,
        );
        assert_eq!(s.census_status, CensusStatus::Stale);
        assert!(s.census_note.contains("stale"), "{}", s.census_note);
        // Stale data is still SHOWN — flagged, not hidden.
        assert_eq!(s.items.len(), 1);
    }

    #[test]
    fn refresh_is_opt_in_and_the_wait_is_capped() {
        assert!(!SurveyQuery::default().refresh_requested());
        for v in ["1", "true", "yes", "on", ""] {
            let q = SurveyQuery {
                refresh: Some(v.to_string()),
                wait_secs: None,
            };
            assert!(q.refresh_requested(), "{v}");
        }
        let q = SurveyQuery {
            refresh: Some("0".to_string()),
            wait_secs: Some(9_999),
        };
        assert!(!q.refresh_requested());
        assert_eq!(q.wait(), Duration::from_secs(MAX_CENSUS_WAIT_SECS));
        assert_eq!(
            SurveyQuery::default().wait(),
            Duration::from_secs(DEFAULT_CENSUS_WAIT_SECS)
        );
    }

    #[test]
    fn removal_rechecks_live_disk_and_refuses_a_vanished_worktree() {
        // The safety invariant a cached census must never weaken: the CANDIDATE
        // set may be minutes old, but `execute_targets` re-evaluates every
        // runner guard against LIVE disk before deleting. A path that no longer
        // exists is refused with `absent` — never removed on the cache's word.
        let gone = "D:/qontinui-root/qontinui-runner-wt-vanished-9d3f1a";
        assert!(!Path::new(gone).exists(), "test fixture must not exist");
        let item = SurveyItem {
            id: norm_path(gone),
            worktree_path: gone.to_string(),
            repo: "qontinui-runner".to_string(),
            branch: None,
            status: "reapable", // the cached survey said GO…
            reason: None,
            reason_detail: None,
            is_dirty: false,
            building: false,
            pinned: false,
            landed_in_main: Some(true),
            attributable_bytes: 4096,
            junctioned_paths: Vec::new(),
            census_head_sha: None,
            census_dir_created_at: None,
            coord_reason: Some("worktree:lifecycle:pr_merged".to_string()),
            ..unattributed_item_fields()
        };
        let outcome = execute_targets(vec![item], /* dry_run */ false);
        // …and the live re-check said NO.
        assert!(outcome.removed.is_empty());
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(outcome.skipped[0].reason, "absent");
        assert!(!outcome.skipped[0].detail.is_empty(), "never a silent drop");
    }

    /// Build a clean, aged, git-initialised target and a survey item for it.
    fn incarnation_fixture(
        head: Option<&str>,
        born: Option<&str>,
    ) -> (tempfile::TempDir, PathBuf, SurveyItem) {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("qontinui-runner");
        std::fs::create_dir_all(&target).unwrap();
        let out = crate::agent_worktree::reclaim::tests::hermetic_git()
            .args(["-c", "init.defaultBranch=main", "init", "-q"])
            .arg(&target)
            .output()
            .expect("git on PATH");
        assert!(out.status.success(), "git init: {out:?}");
        // One commit, so HEAD is READABLE and a bogus census head exercises
        // the MISMATCH arm rather than the unreadable arm.
        let out = crate::agent_worktree::reclaim::tests::hermetic_git()
            .arg("-C")
            .arg(&target)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "git commit: {out:?}");
        filetime::set_file_mtime(
            &target,
            filetime::FileTime::from_unix_time(1_000_000_000, 0),
        )
        .unwrap();
        let wt = target.to_string_lossy().to_string();
        let item = SurveyItem {
            id: norm_path(&wt),
            worktree_path: wt,
            repo: "qontinui-runner".to_string(),
            branch: None,
            status: "reapable",
            reason: None,
            reason_detail: None,
            is_dirty: false,
            building: false,
            pinned: false,
            landed_in_main: Some(true),
            attributable_bytes: 4096,
            junctioned_paths: Vec::new(),
            census_head_sha: head.map(str::to_string),
            census_dir_created_at: born.map(str::to_string),
            coord_reason: Some("worktree:lifecycle:pr_merged".to_string()),
            ..unattributed_item_fields()
        };
        (dir, target, item)
    }

    #[test]
    fn removal_refuses_a_census_head_that_no_longer_matches() {
        let (_d, target, item) =
            incarnation_fixture(Some("0000000000000000000000000000000000000000"), None);
        let outcome = execute_targets(vec![item], /* dry_run */ false);
        assert!(outcome.removed.is_empty(), "{outcome:?}");
        assert_eq!(outcome.skipped.len(), 1, "{outcome:?}");
        assert_eq!(outcome.skipped[0].reason, "incarnation_mismatch");
        assert!(target.exists(), "the target must not be touched");
    }

    #[test]
    fn removal_refuses_a_census_birth_time_that_no_longer_matches() {
        let (_d, target, item) = incarnation_fixture(None, Some("2000-01-01T00:00:00+00:00"));
        let outcome = execute_targets(vec![item], /* dry_run */ false);
        assert!(outcome.removed.is_empty(), "{outcome:?}");
        assert_eq!(outcome.skipped.len(), 1, "{outcome:?}");
        assert_eq!(outcome.skipped[0].reason, "incarnation_mismatch");
        assert!(target.exists(), "the target must not be touched");
    }

    /// The allocation-sibling guard on the on-demand path: a target that
    /// passes every one of its OWN live guards (clean, idle, present) is still
    /// refused while another checkout of the same allocation holds work — as
    /// `sibling-busy`, naming the sibling, and never removed.
    #[test]
    fn removal_waits_while_an_allocation_sibling_is_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("019fbb24-1c2d-7b3e-9f40-5a6b7c8d9e0f");
        let target = agent_dir.join("qontinui-runner");
        let sibling = agent_dir.join("qontinui-schemas");
        for repo in [&target, &sibling] {
            std::fs::create_dir_all(repo).unwrap();
            let out = crate::agent_worktree::reclaim::tests::hermetic_git()
                .args(["-c", "init.defaultBranch=main", "init", "-q"])
                .arg(repo)
                .output()
                .expect("git on PATH");
            assert!(out.status.success(), "git init: {out:?}");
        }
        // Sibling: a STAGED file, so it is dirty under any ambient config.
        std::fs::write(sibling.join("wip.txt"), "uncommitted").unwrap();
        let out = crate::agent_worktree::reclaim::tests::hermetic_git()
            .arg("-C")
            .arg(&sibling)
            .args(["add", "wip.txt"])
            .output()
            .unwrap();
        assert!(out.status.success(), "git add: {out:?}");
        // Target: clean, and aged past the G6 activity window so the target's
        // own `building` guard does not answer first.
        let old = filetime::FileTime::from_unix_time(1_000_000_000, 0);
        filetime::set_file_mtime(&target, old).unwrap();

        let wt = target.to_string_lossy().to_string();
        let item = SurveyItem {
            id: norm_path(&wt),
            worktree_path: wt.clone(),
            repo: "qontinui-runner".to_string(),
            branch: None,
            status: "reapable",
            reason: None,
            reason_detail: None,
            is_dirty: false,
            building: false,
            pinned: false,
            landed_in_main: Some(true),
            attributable_bytes: 4096,
            junctioned_paths: Vec::new(),
            census_head_sha: None,
            census_dir_created_at: None,
            coord_reason: Some("worktree:lifecycle:pr_merged".to_string()),
            ..unattributed_item_fields()
        };
        let outcome = execute_targets(vec![item], /* dry_run */ false);
        assert!(outcome.removed.is_empty(), "{outcome:?}");
        assert_eq!(outcome.skipped.len(), 1, "{outcome:?}");
        assert_eq!(outcome.skipped[0].reason, "sibling-busy");
        // The skipped row names the busy sibling and its state (read through
        // Debug so the assertion does not depend on the row's field layout).
        let row = format!("{:?}", outcome.skipped[0]);
        assert!(row.contains("qontinui-schemas is dirty"), "{row}");
        assert!(target.exists(), "the target must not be touched");
    }

    // -----------------------------------------------------------------------
    // Phase 3 — WIP custody attribution (plan
    // `2026-08-22-wip-custody-rebuild-survivable-attribution`)
    // -----------------------------------------------------------------------

    const OWNER: &str = "aaaa1111-2222-3333-4444-555555555555";
    const GHOST: &str = "gggg9999-0000-0000-0000-000000000000";

    fn attributed_row(path: &str, session: &str, last_seen_epoch: i64) -> WorktreeCensus {
        let mut w = census_row(path, /* dirty */ true, Some(false));
        w.custody_session_id = Some(session.to_string());
        w.custody_session_name = Some("from-record".to_string());
        w.custody_last_seen = Some("2026-08-24T00:00:00Z".to_string());
        w.custody_last_seen_epoch = Some(last_seen_epoch);
        w.custody_wip_ref = Some(format!("refs/wip/{session}"));
        w.custody_wip_commit = Some("9f2cdeadbeef".to_string());
        w.custody_wip_state = Some("captured".to_string());
        w.custody_plan_slug = Some("2026-08-22-wip-custody".to_string());
        w
    }

    /// A GHOST fixture: a custody record that stamps an id and carries **no
    /// name**.
    ///
    /// A session is a ghost iff no name resolves from ANY of the four sources —
    /// the custody record, `~/.qontinui/session-names/`, the account-root
    /// name-files, and the transcripts. Phase 1 made the custody record the
    /// PRIMARY name source, so a fixture that names its own session there is an
    /// attributed row no matter what the directory does or does not know about
    /// the id. `attributed_row` names it unconditionally; a ghost must clear it.
    ///
    /// This is deliberately separate from `session_unresolvable`, which answers
    /// a different question — *is there an account root to build a resume line
    /// from?* — and stays true here either way.
    fn ghost_row(path: &str, last_seen_epoch: i64) -> WorktreeCensus {
        let mut w = attributed_row(path, GHOST, last_seen_epoch);
        w.custody_session_name = None;
        w
    }

    fn directory() -> SessionDirectory {
        SessionDirectory::from_parts(&[(OWNER, "amber-otter")], &[OWNER], 5)
    }

    /// THE invariant: nothing renders blank. A worktree nothing can attribute
    /// says so in words, matching coord's shipped `wip-owners` precedent.
    #[test]
    fn an_unattributable_worktree_renders_the_literal_unattributed_never_blank() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/qontinui-runner-wt-anon";
        let (items, _) = build_survey_items(
            &[census_row(wt, true, Some(false))],
            None,
            &directory(),
            None,
            1_000,
        );
        assert_eq!(items[0].session_label, "unattributed");
        assert!(!items[0].session_label.is_empty());
        assert_eq!(items[0].attribution_source, "none");
        assert_eq!(items[0].attribution_confidence, "none");
        assert_eq!(items[0].owner_live, None, "unknowable, never fabricated");
    }

    /// The custody record is the primary source and it names the owner at the
    /// exact surface the operator already looks at.
    #[test]
    fn the_custody_record_names_the_owner_on_the_survey_row() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/qontinui-runner-wt-owned";
        let (items, _) = build_survey_items(
            &[attributed_row(wt, OWNER, 1_000)],
            None,
            &directory(),
            None,
            1_060,
        );
        let it = &items[0];
        assert_eq!(it.attribution_source, "custody_record");
        assert_eq!(it.attribution_confidence, "strong");
        assert_eq!(it.session_id.as_deref(), Some(OWNER));
        assert_eq!(it.session_name.as_deref(), Some("amber-otter"));
        assert!(it
            .session_label
            .starts_with("amber-otter (session aaaa1111"));
        assert_eq!(it.owner_live, Some(true));
        assert_eq!(it.wip_state.as_deref(), Some("captured"));
        assert_eq!(it.plan_slug.as_deref(), Some("2026-08-22-wip-custody"));
        // Never `pid`: the record's pid is $PPID in bash's namespace.
        assert_eq!(it.last_seen_age_secs, Some(60));
    }

    /// The weak fallback still raises coverage, but is LABELLED weak so it can
    /// never be mistaken for the per-turn record.
    #[test]
    fn the_head_commit_trailer_attributes_weakly_and_says_so() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/qontinui-runner-wt-trailer";
        let mut w = census_row(wt, true, Some(false));
        w.head_session_id = Some(OWNER.to_string());
        let (items, _) = build_survey_items(&[w], None, &directory(), None, 1_000);
        assert_eq!(items[0].attribution_source, "commit_trailer");
        assert_eq!(items[0].attribution_confidence, "weak");
        assert_eq!(
            items[0].owner_live, None,
            "a commit trailer says NOTHING about liveness"
        );
    }

    /// A ghost is never attributed and never blank.
    #[test]
    fn a_ghost_session_renders_unresolvable_on_the_survey_row() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/qontinui-runner-wt-ghost";
        let (items, _) =
            build_survey_items(&[ghost_row(wt, 1_000)], None, &directory(), None, 1_060);
        assert_eq!(
            items[0].session_label,
            format!("session {GHOST} (unresolvable)")
        );
        assert!(items[0].session_unresolvable);
        assert_eq!(items[0].session_name, None);
        assert_eq!(items[0].config_dir, None, "no root ⇒ no resume line later");
    }

    /// The rate is reported against a NAMED predicate — the survey's own
    /// population — because the plan's "594 operable worktrees" denominator is
    /// not reproducible.
    #[test]
    fn the_summary_reports_the_attribution_rate_over_the_surveyed_population() {
        let _amb = crate::test_env::isolated_ambient();
        let a = attributed_row("D:/qontinui-root/wt-a", OWNER, 1_000);
        let b = census_row("D:/qontinui-root/wt-b", true, Some(false));
        let c = census_row("D:/qontinui-root/wt-c", false, Some(false));
        let (items, _) = build_survey_items(&[a, b, c], None, &directory(), None, 1_060);
        let mut summary = SurveySummary::default();
        summarize_attribution(&items, &mut summary);

        assert_eq!(summary.surveyed, 3);
        assert_eq!(summary.attributed, 1);
        assert_eq!(summary.unattributed, 2);
        assert_eq!(summary.attribution_rate, Some(1.0 / 3.0));
        // The WIP denominator is the dirty subset — the population the plan is
        // actually about.
        assert_eq!(summary.wip_surveyed, 2);
        assert_eq!(summary.wip_attributed, 1);
        assert_eq!(summary.wip_attributed_by_custody, 1);
        assert_eq!(summary.wip_attribution_rate, Some(0.5));
    }

    /// Over a PARTIAL coord ownership index, an ownerless row must SAY so on
    /// the row (label + source) and be counted apart from the confident
    /// `unattributed`; an attributed row is untouched. Over a complete index
    /// the same rows render the literal `unattributed`.
    #[test]
    fn a_partial_ownership_index_relabels_ownerless_rows_and_counts_them_apart() {
        let _amb = crate::test_env::isolated_ambient();
        let a = attributed_row("D:/qontinui-root/wt-a", OWNER, 1_000);
        let b = census_row("D:/qontinui-root/wt-b", true, Some(false));
        let c = census_row("D:/qontinui-root/wt-c", false, Some(false));
        let rows = [a, b, c];
        let whole = CoordOwnership::default();
        let partial = whole
            .clone()
            .with_partial(Some("stopped at the 100-page bound".to_string()));

        let (items, _) = build_survey_items(&rows, None, &directory(), Some(&partial), 1_060);
        let mut summary = SurveySummary::default();
        summarize_attribution(&items, &mut summary);
        for i in &items {
            if i.session_id.is_some() {
                assert_eq!(i.attribution_source, "custody_record");
            } else {
                assert_eq!(i.session_label, "unattributed-partial-coord-index");
                assert_eq!(i.attribution_source, "none_partial_coord_index");
            }
        }
        assert_eq!(summary.surveyed, 3);
        assert_eq!(summary.attributed, 1);
        assert_eq!(
            summary.unattributed, 0,
            "no row over a partial index may be counted as confidently unattributed"
        );
        assert_eq!(summary.unattributed_partial_coord_index, 2);

        let (items, _) = build_survey_items(&rows, None, &directory(), Some(&whole), 1_060);
        let mut summary = SurveySummary::default();
        summarize_attribution(&items, &mut summary);
        assert!(items
            .iter()
            .filter(|i| i.session_id.is_none())
            .all(|i| i.session_label == "unattributed" && i.attribution_source == "none"));
        assert_eq!(summary.unattributed, 2);
        assert_eq!(summary.unattributed_partial_coord_index, 0);
    }

    /// An empty population is UNKNOWN coverage, not 0%.
    #[test]
    fn an_empty_population_reports_rate_none_never_zero() {
        let mut summary = SurveySummary::default();
        summarize_attribution(&[], &mut summary);
        assert_eq!(summary.attribution_rate, None);
        assert_eq!(summary.wip_attribution_rate, None);
    }

    // ---- the orphan report --------------------------------------------------

    fn survey_of(rows: Vec<WorktreeCensus>, dir: &SessionDirectory, now_epoch: i64) -> Survey {
        let (items, _) = build_survey_items(&rows, None, dir, None, now_epoch);
        let mut summary = SurveySummary {
            session_roots_scanned: dir.roots_scanned(),
            coord_ownership_reachable: false,
            ..Default::default()
        };
        summarize_attribution(&items, &mut summary);
        Survey {
            device_id: None,
            coord_reachable: false,
            coord_error: None,
            coord_pull_source: None,
            coord_pull_taken_at: None,
            coord_pull_age_secs: None,
            poller: reclaim::poller_health(),
            remove_armed: false,
            canonical_excluded: 0,
            items,
            summary,
            census_status: CensusStatus::Fresh,
            census_taken_at: Some("2026-08-24T00:00:00Z".to_string()),
            census_age_secs: Some(10),
            census_build_ms: Some(1),
            census_refreshing: false,
            census_note: String::new(),
        }
    }

    /// The predicate: dirty AND not-live AND (no record OR stale record). A
    /// LIVE owner's dirty tree must stay out — that is the difference between
    /// a triage list and a wall of noise.
    #[test]
    fn the_orphan_report_excludes_a_live_owner_and_includes_a_stale_one() {
        let _amb = crate::test_env::isolated_ambient();
        let live = attributed_row("D:/qontinui-root/wt-live", OWNER, 10_000);
        let stale = attributed_row("D:/qontinui-root/wt-stale", OWNER, 0);
        let clean = census_row("D:/qontinui-root/wt-clean", false, Some(false));
        let now = 10_060i64;
        let s = survey_of(vec![live, stale, clean], &directory(), now);
        let report = build_wip_orphans(&s, chrono::Utc::now());

        assert_eq!(report.scanned, 3);
        assert_eq!(report.wip_total, 2, "only the two dirty rows hold WIP");
        assert_eq!(report.orphans.len(), 1);
        let o = &report.orphans[0];
        assert_eq!(o.worktree_path, "D:/qontinui-root/wt-stale");
        assert_eq!(o.orphan_reason, "custody-stale");
        assert!(o.custody_stale);
        // NOT Some(false): 2h of custody silence is UNKNOWABLE liveness, never a
        // death claim (a session idle awaiting the operator, blocked on a build,
        // or watching CI is alive and quiet). The observation is carried by
        // `custody_stale` + `last_seen_age_secs`, as evidence rather than verdict.
        assert_eq!(o.owner_live, None);
        assert!(o.last_seen_age_secs.unwrap() > custody::CUSTODY_STALE_AFTER_SECS);
        assert!(report.predicate.contains("is_dirty"));
    }

    /// A partial coord ownership index (the cursor walk stopped at its bound)
    /// must reach the orphan report — both as a field and in the prose note —
    /// so an `unattributed-wip` row is not read as proof nobody owns it.
    #[test]
    fn a_partial_ownership_index_is_declared_on_the_orphan_report() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/wt-anon";
        let mut s = survey_of(vec![census_row(wt, true, Some(false))], &directory(), 1_000);
        let partial = CoordOwnership::default()
            .with_partial(Some("stopped at the 100-page bound".to_string()));
        let (items, _) = build_survey_items(
            &[census_row(wt, true, Some(false))],
            None,
            &directory(),
            Some(&partial),
            1_000,
        );
        s.items = items;
        s.summary.coord_ownership_reachable = true;
        s.summary.coord_ownership_partial = partial.partial.clone();
        summarize_attribution(&s.items, &mut s.summary);
        let report = build_wip_orphans(&s, chrono::Utc::now());
        assert_eq!(
            report.orphans[0].session_label, "unattributed-partial-coord-index",
            "the row itself must not claim a confident 'unattributed'"
        );
        assert_eq!(
            report.orphans[0].attribution_source,
            "none_partial_coord_index"
        );
        assert_eq!(
            report.coord_ownership_partial.as_deref(),
            Some("stopped at the 100-page bound")
        );
        assert!(report.note.contains("PARTIAL"), "{}", report.note);
        assert_eq!(
            report.orphans[0].orphan_reason, "unattributed-partial-coord-index",
            "a row the partial index did not cover must not claim nobody owns it"
        );

        let whole = survey_of(vec![census_row(wt, true, Some(false))], &directory(), 1_000);
        let report = build_wip_orphans(&whole, chrono::Utc::now());
        assert_eq!(report.coord_ownership_partial, None);
        assert!(!report.note.contains("PARTIAL"));
        assert_eq!(report.orphans[0].orphan_reason, "unattributed-wip");
    }

    /// A dirty worktree nobody owns is the population the whole plan exists
    /// for, and it must be IN the report with a stated reason — not dropped
    /// for lacking a session id.
    #[test]
    fn a_dirty_worktree_with_no_owner_is_reported_as_unattributed_wip() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/wt-anon";
        let s = survey_of(vec![census_row(wt, true, Some(false))], &directory(), 1_000);
        let report = build_wip_orphans(&s, chrono::Utc::now());
        assert_eq!(report.orphans.len(), 1);
        let o = &report.orphans[0];
        assert_eq!(o.orphan_reason, "unattributed-wip");
        assert_eq!(o.session_label, "unattributed");
        assert_eq!(o.resume_command, None, "nothing to resume — never a guess");
        assert!(
            o.wip_summary.contains("no custody record"),
            "the summary must say the work is captured NOWHERE: {}",
            o.wip_summary
        );
        assert!(o.inspect_command.contains("status --porcelain"));
    }

    // ---- unreadable trees are not WIP (2026-08-30 round-3 review) ----------
    //
    // `is_dirty` fails CLOSED: a tree whose `git status` never answered
    // publishes `true` exactly like a tree full of work, so coord's G1 gate
    // defers instead of deleting. That is correct for the gate and WRONG for
    // every surface that describes the row. `is_dirty_known` is the half that
    // tells them apart; these pin that it actually reaches the triage output.

    /// A tree the census could not read: dirty (fail-closed) but NOT measured.
    /// This is what `dirty::DirtyVerdict::Unknown` publishes.
    fn unreadable_row(path: &str) -> WorktreeCensus {
        let mut w = census_row(path, /* dirty */ true, Some(false));
        w.is_dirty_known = false;
        w
    }

    /// The WIP counters must not mix a measurement with an absence of one.
    #[test]
    fn an_unreadable_tree_is_counted_separately_and_never_as_wip() {
        let _amb = crate::test_env::isolated_ambient();
        let measured = attributed_row("D:/qontinui-root/wt-measured", OWNER, 1_000);
        let unreadable = unreadable_row("D:/qontinui-root/wt-unreadable");
        let clean = census_row("D:/qontinui-root/wt-clean", false, Some(false));
        let (items, _) = build_survey_items(
            &[measured, unreadable, clean],
            None,
            &directory(),
            None,
            1_060,
        );
        let mut summary = SurveySummary::default();
        summarize_attribution(&items, &mut summary);

        assert_eq!(summary.surveyed, 3);
        assert_eq!(
            summary.wip_surveyed, 1,
            "only the MEASURED dirty row is WIP — the unreadable one is not evidence of work"
        );
        assert_eq!(summary.wip_attributed, 1);
        assert_eq!(
            summary.wip_attribution_rate,
            Some(1.0),
            "the rate must not be dragged down by a row nothing could attribute because \
             nothing could read it"
        );
        assert_eq!(summary.wip_unreadable, 1);

        // Still blocked from removal — the fail-closed bool is untouched.
        let u = items
            .iter()
            .find(|i| i.worktree_path.ends_with("wt-unreadable"))
            .expect("row present");
        assert!(u.is_dirty, "the G1 bool still fails closed");
        assert!(!u.is_dirty_known);
        assert_eq!(u.status, "blocked");
        // The REFUSAL is identical; the SENTENCE is not. `dirty` here told the
        // operator "commit or stash it first" for a tree on a dead mount — an
        // instruction that fails for the very reason the probe did.
        assert_eq!(u.reason, Some("dirtiness-unknown"));
        let detail = u.reason_detail.expect("a refusal is never unexplained");
        assert!(
            detail.contains("could NOT be measured"),
            "the panel must say the probe never answered: {detail}"
        );
        assert!(
            !detail.contains("commit or stash"),
            "must not hand out an instruction that fails the same way: {detail}"
        );
    }

    /// The panel keys its badge and its tone off `reason`, so the two arms of
    /// G1 must be distinguishable there — and a MEASURED dirty tree must keep
    /// the actionable sentence it has always had.
    #[test]
    fn a_measured_dirty_tree_keeps_the_commit_or_stash_sentence() {
        let _amb = crate::test_env::isolated_ambient();
        let measured = attributed_row("D:/qontinui-root/wt-measured", OWNER, 1_000);
        let (items, _) = build_survey_items(&[measured], None, &directory(), None, 1_060);
        let m = &items[0];
        assert!(m.is_dirty && m.is_dirty_known);
        assert_eq!(m.reason, Some("dirty"));
        assert!(m
            .reason_detail
            .expect("detail")
            .contains("commit or stash it first"));
    }

    /// The guard itself, at the unit level. Both arms refuse — that is G1 and
    /// it is inviolable — and the unmeasured arm refuses even if a future
    /// producer ever hands us `is_dirty: false` alongside it.
    #[test]
    fn the_guard_splits_g1_by_whether_the_dirtiness_was_measured() {
        let base = CandidateFacts {
            root_exists: true,
            coord_reapable: true,
            ..Default::default()
        };
        assert_eq!(
            classify(&CandidateFacts {
                is_dirty: true,
                is_dirty_known: true,
                ..base.clone()
            }),
            Decision::Skip(SkipReason::Dirty)
        );
        assert_eq!(
            classify(&CandidateFacts {
                is_dirty: true,
                is_dirty_known: false,
                ..base.clone()
            }),
            Decision::Skip(SkipReason::DirtinessUnknown)
        );
        assert_eq!(
            classify(&CandidateFacts {
                is_dirty: false,
                is_dirty_known: false,
                ..base.clone()
            }),
            Decision::Skip(SkipReason::DirtinessUnknown),
            "an unmeasured tree fails closed on its own, not on the fail-closed bool"
        );
        // And the default facts describe a MEASURED clean tree, so the
        // hand-written `Default` cannot silently block every construction.
        assert_eq!(classify(&base), Decision::Reap);
    }

    /// The triage row must SAY it could not read the tree — not render
    /// "uncommitted work with no custody record", which asserts work exists on
    /// the strength of a probe that returned nothing.
    #[test]
    fn an_unreadable_tree_is_reported_as_dirtiness_unknown_not_unattributed_wip() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/wt-unreadable";
        let s = survey_of(vec![unreadable_row(wt)], &directory(), 1_000);
        let report = build_wip_orphans(&s, chrono::Utc::now());

        assert_eq!(report.scanned, 1);
        assert_eq!(
            report.wip_total, 0,
            "nothing measured any work here — 0, and the report says why"
        );
        assert_eq!(report.wip_unreadable, 1);
        assert_eq!(
            report.orphans.len(),
            1,
            "stuck IS the finding — never dropped"
        );

        let o = &report.orphans[0];
        assert_eq!(o.orphan_reason, "dirtiness-unknown");
        assert!(
            o.wip_summary.contains("UNKNOWN"),
            "the summary must state the probe never answered: {}",
            o.wip_summary
        );
        assert!(
            !o.wip_summary.contains("no custody record"),
            "must not assert uncommitted work exists: {}",
            o.wip_summary
        );
        // The one command that still works is still offered.
        assert!(o.inspect_command.contains("status --porcelain"));
        // And the note refuses to read the 0 as an all-clear.
        assert!(
            report.note.contains("lower bound"),
            "note must not present 0 measured WIP as an all-clear: {}",
            report.note
        );
        // The published predicate carries the new arm, so a reader does not
        // have to infer the vocabulary from the rows present.
        assert!(report.predicate.contains("dirtiness-unknown"));
    }

    /// **The note's arithmetic, not a substring of it.**
    ///
    /// `orphans.len()` counts BOTH arms; `wip_total` deliberately counts only
    /// the measured one. The old sentence framed the first as a subset of the
    /// second — "1 row(s) reported: worktrees holding uncommitted work with no
    /// live owner, out of 0 that hold measured work" — which is the
    /// aggregate-level form of the very fabrication `is_dirty_known` exists to
    /// stop. Each count must now be stated against the population it is
    /// actually drawn from, and the two must partition the rows.
    #[test]
    fn the_note_states_each_count_against_the_population_it_is_drawn_from() {
        let _amb = crate::test_env::isolated_ambient();
        // 1 measured-WIP orphan, 1 unreadable orphan, 1 measured-WIP row whose
        // owner is LIVE (counted in wip_total, not an orphan).
        let measured_orphan = attributed_row("D:/qontinui-root/wt-stale", OWNER, 1_000);
        let mut live = attributed_row("D:/qontinui-root/wt-live", OWNER, 9_990);
        live.custody_session_id = Some(OWNER.to_string());
        let unreadable = unreadable_row("D:/qontinui-root/wt-unreadable");

        let s = survey_of(
            vec![measured_orphan, live, unreadable],
            &directory(),
            10_000,
        );
        let report = build_wip_orphans(&s, chrono::Utc::now());

        // The populations, each measured independently of the prose.
        assert_eq!(report.wip_total, 2, "two MEASURED dirty trees");
        assert_eq!(report.wip_unreadable, 1);
        assert_eq!(report.orphans.len(), 2, "the live owner's tree is not one");
        assert_eq!(report.orphans_with_measured_wip, 1);
        assert_eq!(report.orphans_with_unknown_dirtiness, 1);

        // THE INVARIANTS the old sentence violated.
        assert_eq!(
            report.orphans_with_measured_wip + report.orphans_with_unknown_dirtiness,
            report.orphans.len(),
            "every reported row belongs to exactly one arm"
        );
        assert!(
            report.orphans_with_measured_wip <= report.wip_total,
            "the measured-WIP orphan count is a SUBSET of the measured-WIP population"
        );
        assert!(
            report.orphans_with_unknown_dirtiness <= report.wip_unreadable,
            "the unreadable orphan count is a SUBSET of the unreadable population"
        );

        // And the prose says exactly those numbers — no count is presented
        // "out of" a population it is not drawn from.
        let expected_head = format!(
            "{} row(s) reported = {} of {} worktree(s) holding MEASURED uncommitted work",
            report.orphans.len(),
            report.orphans_with_measured_wip,
            report.wip_total
        );
        assert!(
            report.note.starts_with(&expected_head),
            "note must open with the arithmetic it is claiming.\n  expected: {expected_head}\n  got:      {}",
            report.note
        );
        let expected_unknown = format!(
            ", plus {} of {} whose dirtiness could NOT be measured",
            report.orphans_with_unknown_dirtiness, report.wip_unreadable
        );
        assert!(
            report.note.contains(&expected_unknown),
            "note must state the unreadable arm against ITS population.\n  expected: {expected_unknown}\n  got:      {}",
            report.note
        );
        // The exact shape the fixture that shipped this defect rendered.
        assert!(
            !report.note.contains("out of 0 that hold measured work"),
            "the superset-framed sentence must be gone: {}",
            report.note
        );
    }

    /// The regression the round-3 review found: the report's own fixture
    /// (`orphans = 1, wip_total = 0, wip_unreadable = 1`) used to render a
    /// count "out of 0". Same arithmetic assertions, on the degenerate shape.
    #[test]
    fn a_report_of_only_unreadable_rows_never_counts_them_out_of_the_wip_total() {
        let _amb = crate::test_env::isolated_ambient();
        let s = survey_of(
            vec![unreadable_row("D:/qontinui-root/wt-unreadable")],
            &directory(),
            1_000,
        );
        let report = build_wip_orphans(&s, chrono::Utc::now());

        assert_eq!(report.orphans.len(), 1);
        assert_eq!(report.wip_total, 0);
        assert_eq!(report.orphans_with_measured_wip, 0);
        assert_eq!(report.orphans_with_unknown_dirtiness, 1);
        assert!(
            report
                .note
                .starts_with("1 row(s) reported = 0 of 0 worktree(s) holding MEASURED"),
            "the 1 must NOT be framed as drawn from the 0: {}",
            report.note
        );
        assert!(
            report
                .note
                .contains("plus 1 of 1 whose dirtiness could NOT be measured"),
            "and the row it IS drawn from must be named: {}",
            report.note
        );
    }

    /// **`git stash apply` and `--resume` are not offered for a tree nobody
    /// could read.** A `dirtiness-unknown` row can still carry a custody
    /// record from an earlier turn — `wip_state: captured`, a `wip_commit`, an
    /// account root — so both lines used to render beside a summary that says
    /// nothing measured any work here. `git stash apply` fails for the exact
    /// reason the probe did, and `--resume` drops an agent into the wedged
    /// tree. `census.rs` names this pairing as the defect; only the sentence
    /// had been fixed.
    #[test]
    fn an_unreadable_row_renders_no_stash_and_no_resume_only_the_inspect_line() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/wt-unreadable-with-record";
        let mut w = attributed_row(wt, OWNER, 0); // stale owner, captured WIP
        w.is_dirty_known = false;

        // Precondition: this fixture DOES carry everything both lines need.
        assert_eq!(w.custody_wip_state.as_deref(), Some("captured"));
        assert!(w.custody_wip_commit.is_some());

        let s = survey_of(vec![w], &directory(), 1_000_000);
        let report = build_wip_orphans(&s, chrono::Utc::now());
        let o = &report.orphans[0];

        assert_eq!(o.orphan_reason, "dirtiness-unknown");
        assert_eq!(
            o.recover_wip_command, None,
            "a stash-apply line fails the same way the probe did"
        );
        assert_eq!(
            o.resume_command, None,
            "never send an agent into a tree whose git did not answer"
        );
        // The raw fields are still published — the report withholds the
        // COMMANDS, not the evidence.
        assert_eq!(o.wip_state.as_deref(), Some("captured"));
        assert!(o.wip_commit.is_some());
        // And the one line that answers the row's actual question is offered.
        assert!(o.inspect_command.contains("status --porcelain"));
    }

    /// The other side of the same gate: a MEASURED row with the identical
    /// custody record still gets both lines. The suppression is keyed on the
    /// measurement, not on the record.
    #[test]
    fn a_measured_row_with_the_same_record_still_gets_both_commands() {
        let _amb = crate::test_env::isolated_ambient();
        let wt = "D:/qontinui-root/wt-measured-with-record";
        let s = survey_of(vec![attributed_row(wt, OWNER, 0)], &directory(), 1_000_000);
        let report = build_wip_orphans(&s, chrono::Utc::now());
        let o = &report.orphans[0];

        assert_ne!(o.orphan_reason, "dirtiness-unknown");
        assert!(
            o.recover_wip_command
                .as_deref()
                .is_some_and(|c| c.contains("stash apply")),
            "a measured WIP row keeps its recovery line"
        );
        assert!(o.resume_command.is_some());
    }

    /// [`WIP_ORPHAN_PREDICATE`] advertises "(is_dirty **OR** dirtiness
    /// unmeasurable)". `orphan_reason_for` tested `is_dirty` alone, which is
    /// vacuously equivalent ONLY because today's single producer derives that
    /// bool from `DirtyVerdict::as_conservative_bool()`. They are two
    /// independent `pub bool`s on a public struct, so this pins the published
    /// predicate against the field combination a second producer would create.
    #[test]
    fn the_predicate_admits_an_unmeasured_row_even_if_the_bool_says_clean() {
        let _amb = crate::test_env::isolated_ambient();
        let mut item = unreadable_survey_item();
        item.is_dirty = false; // the combination the published predicate covers
        item.is_dirty_known = false;
        assert_eq!(
            orphan_reason_for(&item, false),
            Some("dirtiness-unknown"),
            "the code must implement the predicate it publishes"
        );

        // A measured-clean row is still not an orphan — the OR did not widen
        // the report to everything.
        item.is_dirty_known = true;
        assert_eq!(orphan_reason_for(&item, false), None);
    }

    /// A survey item with no owner and no measurement — the shape the
    /// predicate test drives directly.
    fn unreadable_survey_item() -> SurveyItem {
        let (items, _) = build_survey_items(
            &[unreadable_row("D:/qontinui-root/wt-predicate")],
            None,
            &directory(),
            None,
            1_000,
        );
        items.into_iter().next().expect("one row")
    }

    /// A LIVE owner still keeps a row out — unreadable or not. The report is a
    /// triage list, not a wall of noise.
    #[test]
    fn an_unreadable_tree_with_a_live_owner_is_still_not_an_orphan() {
        let _amb = crate::test_env::isolated_ambient();
        let mut w = unreadable_row("D:/qontinui-root/wt-live-unreadable");
        w.custody_session_id = Some(OWNER.to_string());
        w.custody_last_seen_epoch = Some(10_000);
        let s = survey_of(vec![w], &directory(), 10_010);
        let report = build_wip_orphans(&s, chrono::Utc::now());
        assert_eq!(report.orphans.len(), 0);
        assert_eq!(
            report.wip_unreadable, 1,
            "still counted, just not an orphan"
        );
    }

    /// The ready-to-run lines. The resume line MUST name the account root that
    /// actually holds the transcript; a ghost gets NO line rather than a
    /// wrong one.
    #[test]
    fn the_resume_line_names_the_resolving_account_root_and_a_ghost_gets_none() {
        let _amb = crate::test_env::isolated_ambient();
        let owned = attributed_row("D:/qontinui-root/wt-owned", OWNER, 0);
        let ghost = ghost_row("D:/qontinui-root/wt-ghost", 0);
        let s = survey_of(vec![owned, ghost], &directory(), 10_000);
        let report = build_wip_orphans(&s, chrono::Utc::now());
        assert_eq!(report.orphans.len(), 2);

        let owned = report
            .orphans
            .iter()
            .find(|o| o.worktree_path.ends_with("wt-owned"))
            .unwrap();
        let cmd = owned.resume_command.as_deref().unwrap();
        assert!(cmd.contains("CLAUDE_CONFIG_DIR="), "{cmd}");
        assert!(cmd.contains(OWNER), "{cmd}");
        assert!(cmd.contains("D:/qontinui-root/wt-owned"), "{cmd}");
        // And the WIP itself is recoverable from the Phase-2 snapshot.
        assert_eq!(
            owned.recover_wip_command.as_deref(),
            Some("git -C \"D:/qontinui-root/wt-owned\" stash apply 9f2cdeadbeef")
        );

        let ghost = report
            .orphans
            .iter()
            .find(|o| o.worktree_path.ends_with("wt-ghost"))
            .unwrap();
        assert_eq!(
            ghost.resume_command, None,
            "a resume under the wrong CLAUDE_CONFIG_DIR reads like 'session never existed'"
        );
        assert!(ghost.session_unresolvable);
    }

    /// A pending census is UNKNOWN, never "nothing is orphaned".
    #[test]
    fn a_pending_census_says_not_known_yet_rather_than_nothing_is_orphaned() {
        let mut s = survey_of(Vec::new(), &directory(), 0);
        s.census_status = CensusStatus::Pending;
        let report = build_wip_orphans(&s, chrono::Utc::now());
        assert!(report.orphans.is_empty());
        assert!(
            report.note.contains("not known yet"),
            "the note must not imply an empty answer: {}",
            report.note
        );
    }

    #[test]
    fn humanize_secs_renders_the_as_of_label() {
        assert_eq!(humanize_secs(0), "0s");
        assert_eq!(humanize_secs(59), "59s");
        assert_eq!(humanize_secs(95), "1m 35s");
        assert_eq!(humanize_secs(3_600), "1h 0m");
        assert_eq!(humanize_secs(7_860), "2h 11m");
    }

    /// The coord token list, pinned as a literal. coord's
    /// `every_defer_reason_maps_to_a_named_skip_reason` mirrors this exact
    /// list, so a token added on either side without the other breaks the
    /// pair. Every entry must land on a NAMED arm — `NotCleared` is the
    /// "coord never saw this path" answer and may not stand in for a known
    /// verdict — and no two tokens may collapse onto one arm.
    #[test]
    fn every_known_coord_defer_token_maps_to_a_named_arm() {
        let expected: &[&str] = &[
            "dirty",
            "not_landed",
            "other_live_reference",
            "serialize_claim_active",
            "grace_pending",
            "not_a_candidate",
            "pinned",
            "stale_census",
            "undeclared_not_removable",
            "landed_idle_not_removable",
        ];
        let tokens: Vec<&str> = KNOWN_COORD_DEFER_TOKENS.iter().map(|(t, _)| *t).collect();
        assert_eq!(
            tokens, expected,
            "the coord token table changed — update coord's pair"
        );

        let mut arms: Vec<&str> = Vec::new();
        for &(token, reason) in KNOWN_COORD_DEFER_TOKENS {
            assert_ne!(
                reason,
                SkipReason::NotCleared,
                "{token} must map to a named arm"
            );
            assert_eq!(SkipReason::from_coord_token(token), reason, "{token}");
            arms.push(reason.as_str());
        }
        let n = arms.len();
        arms.sort_unstable();
        arms.dedup();
        assert_eq!(
            arms.len(),
            n,
            "two coord tokens collapsed onto one SkipReason"
        );
    }

    #[test]
    fn a_blocked_entry_with_a_newer_coord_token_renders_its_named_reason() {
        // End to end through the survey: coord's `blocked` entry carrying a
        // token this build knows must surface as that reason, never as
        // `not-cleared`.
        let _amb = crate::test_env::isolated_ambient();
        let path = "D:/qontinui-root/agent-worktrees/aaa/qontinui-runner";
        let pull: ReclaimPull = serde_json::from_value(serde_json::json!({
            "instructions": [],
            "blocked": [{
                "worktree_path": path,
                "repo": "qontinui-runner",
                "reason": "landed_idle_not_removable",
            }],
        }))
        .unwrap();
        let (items, _) = build_survey_items(
            &[census_row(path, false, Some(false))],
            Some(&pull),
            &SessionDirectory::empty(),
            None,
            0,
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].status, "blocked");
        assert_eq!(items[0].reason, Some("landed-idle-not-removable"));
    }

    /// Every `SkipReason` variant — the list the per-variant tests iterate.
    const ALL_SKIP_REASONS: [SkipReason; 17] = [
        SkipReason::Dirty,
        SkipReason::DirtinessUnknown,
        SkipReason::Pinned,
        SkipReason::SessionLive,
        SkipReason::Building,
        SkipReason::NotLanded,
        SkipReason::MainMerge,
        SkipReason::Grace,
        SkipReason::NotACandidate,
        SkipReason::StaleCensus,
        SkipReason::UndeclaredNotRemovable,
        SkipReason::LandedIdleNotRemovable,
        SkipReason::NotCleared,
        SkipReason::CoordUnreachable,
        SkipReason::Absent,
        SkipReason::NotReapable,
        SkipReason::SiblingBusy,
    ];

    #[test]
    fn skip_reason_serde_label_equals_as_str() {
        for reason in ALL_SKIP_REASONS {
            assert_eq!(
                serde_json::to_value(reason).unwrap(),
                serde_json::Value::String(reason.as_str().to_string()),
                "{reason:?}"
            );
        }
    }

    #[test]
    fn skip_reasons_all_have_distinct_tokens_and_details() {
        let all = ALL_SKIP_REASONS;
        let mut tokens: Vec<&str> = all.iter().map(|r| r.as_str()).collect();
        tokens.sort_unstable();
        let unique = {
            let mut t = tokens.clone();
            t.dedup();
            t
        };
        assert_eq!(tokens.len(), unique.len(), "reason tokens must be distinct");
        for r in all {
            assert!(!r.detail().is_empty(), "{:?} needs a detail sentence", r);
        }
    }

    // -----------------------------------------------------------------------
    // Plan 2026-11-28-reclaimable-survey-serves-the-reclaim-pollers-last-good-coord-pull
    // — the survey's coord half is snapshot-first, bounded by age.
    // -----------------------------------------------------------------------

    const SNAP_BASE: &str = "https://coord.example.test";

    fn last_good(
        device_id: Uuid,
        base: &str,
        taker: reclaim::PullTaker,
        now: chrono::DateTime<chrono::Utc>,
        age_secs: i64,
    ) -> reclaim::LastGoodPull {
        reclaim::LastGoodPull {
            device_id,
            coord_base: base.to_string(),
            pull: std::sync::Arc::new(pull_with(Vec::new())),
            taken_at: now - chrono::Duration::seconds(age_secs),
            taker,
        }
    }

    fn device() -> Uuid {
        Uuid::from_u128(0x5ff7_0e5b)
    }

    /// (1) A poller snapshot aged 599 s is in bound: the survey is reachable,
    /// names the poller as its source, and reports the age.
    #[test]
    fn a_599s_poller_snapshot_reads_reachable_and_says_where_it_came_from() {
        let _amb = crate::test_env::isolated_ambient();
        let now = chrono::Utc::now();
        let pull = pull_with(Vec::new());
        let provenance = PullProvenance {
            source: PullSource::PollerSnapshot,
            taken_at: now - chrono::Duration::seconds(599),
            age_secs: 599,
        };
        let census = snapshot_of(Vec::new(), now, chrono::Duration::seconds(30));
        let s = assemble_survey(
            Some(&census),
            Some((&pull, &provenance)),
            Some(device()),
            None,
            false,
            None,
            now,
            &SessionDirectory::empty(),
            None,
            None,
        );
        assert!(s.coord_reachable);
        assert_eq!(s.coord_pull_age_secs, Some(599));
        let wire = serde_json::to_value(&s).expect("survey serializes");
        assert_eq!(wire["coord_pull_source"], "poller_snapshot");
        assert_eq!(wire["coord_pull_age_secs"], 599);
        assert!(wire["coord_pull_taken_at"].is_string());
        assert!(
            s.census_note
                .contains("reclaim poller's pull from 9m 59s ago"),
            "the note must name the source and age: {}",
            s.census_note
        );
    }

    /// A live pull is labelled "live", age 0.
    #[test]
    fn a_live_pull_is_labelled_live_with_age_zero() {
        let now = chrono::Utc::now();
        let pull = pull_with(Vec::new());
        let provenance = PullProvenance::live(now);
        let s = assemble_survey(
            None,
            Some((&pull, &provenance)),
            Some(device()),
            None,
            false,
            None,
            now,
            &SessionDirectory::empty(),
            None,
            None,
        );
        let wire = serde_json::to_value(&s).expect("survey serializes");
        assert_eq!(wire["coord_pull_source"], "live");
        assert_eq!(wire["coord_pull_age_secs"], 0);
    }

    /// The boundary sits at 600 s, the literal: 600 in bound, 601 out.
    #[test]
    fn the_snapshot_bound_is_600_seconds() {
        assert_eq!(COORD_PULL_STALE_AFTER_SECS, 600);
        let now = chrono::Utc::now();
        let snap = last_good(device(), SNAP_BASE, reclaim::PullTaker::Poller, now, 600);
        assert!(matches!(
            choose_pull(
                PullPolicy::SnapshotFirst,
                Some(snap),
                Some((device(), SNAP_BASE)),
                now
            ),
            PullChoice::Snapshot { .. }
        ));
    }

    /// (2) A snapshot aged 601 s is absent: the selector pulls live.
    #[test]
    fn a_601s_snapshot_is_absent_and_the_selector_pulls_live() {
        let now = chrono::Utc::now();
        let snap = last_good(device(), SNAP_BASE, reclaim::PullTaker::Poller, now, 601);
        assert!(matches!(
            choose_pull(
                PullPolicy::SnapshotFirst,
                Some(snap),
                Some((device(), SNAP_BASE)),
                now
            ),
            PullChoice::Live
        ));
    }

    /// (3) LiveOnly never uses a snapshot, however fresh — `reclaim_now`'s
    /// coord half authorizes removals.
    #[test]
    fn live_only_ignores_even_a_10s_old_snapshot() {
        let now = chrono::Utc::now();
        let snap = last_good(device(), SNAP_BASE, reclaim::PullTaker::Poller, now, 10);
        assert!(matches!(
            choose_pull(
                PullPolicy::LiveOnly,
                Some(snap.clone()),
                Some((device(), SNAP_BASE)),
                now
            ),
            PullChoice::Live
        ));
        // …while the same snapshot IS used snapshot-first, so the LiveOnly
        // assertion above is not vacuous.
        assert!(matches!(
            choose_pull(
                PullPolicy::SnapshotFirst,
                Some(snap),
                Some((device(), SNAP_BASE)),
                now
            ),
            PullChoice::Snapshot { .. }
        ));
    }

    /// (4) A snapshot taken for another device is not used.
    #[test]
    fn a_snapshot_for_another_device_is_not_used() {
        let now = chrono::Utc::now();
        let other = Uuid::from_u128(0xeb21_55ed);
        let snap = last_good(other, SNAP_BASE, reclaim::PullTaker::Poller, now, 10);
        assert!(matches!(
            choose_pull(
                PullPolicy::SnapshotFirst,
                Some(snap),
                Some((device(), SNAP_BASE)),
                now
            ),
            PullChoice::Live
        ));
    }

    /// (4b) A snapshot taken from another coord base (a profile switch) is
    /// not used.
    #[test]
    fn a_snapshot_from_another_coord_base_is_not_used() {
        let now = chrono::Utc::now();
        let snap = last_good(
            device(),
            "https://other-coord.example.test",
            reclaim::PullTaker::Poller,
            now,
            10,
        );
        assert!(matches!(
            choose_pull(
                PullPolicy::SnapshotFirst,
                Some(snap),
                Some((device(), SNAP_BASE)),
                now
            ),
            PullChoice::Live
        ));
        // Unconfigured (no device / base) never matches either.
        let snap = last_good(device(), SNAP_BASE, reclaim::PullTaker::Poller, now, 10);
        assert!(matches!(
            choose_pull(PullPolicy::SnapshotFirst, Some(snap), None, now),
            PullChoice::Live
        ));
    }

    /// A snapshot stamped in the future (the wall clock stepped back) is not
    /// trusted.
    #[test]
    fn a_snapshot_from_the_future_is_not_used() {
        let now = chrono::Utc::now();
        let snap = last_good(device(), SNAP_BASE, reclaim::PullTaker::Poller, now, -30);
        assert!(matches!(
            choose_pull(
                PullPolicy::SnapshotFirst,
                Some(snap),
                Some((device(), SNAP_BASE)),
                now
            ),
            PullChoice::Live
        ));
    }

    /// (5) A failed live pull with only an over-age snapshot reads
    /// `coord_reachable: false` and every row is blocked `coord-unreachable`.
    #[test]
    fn a_failed_live_pull_with_only_an_over_age_snapshot_is_unreachable() {
        let _amb = crate::test_env::isolated_ambient();
        let now = chrono::Utc::now();
        let snap = last_good(device(), SNAP_BASE, reclaim::PullTaker::Poller, now, 601);
        // The selector refuses the over-age snapshot…
        assert!(matches!(
            choose_pull(
                PullPolicy::SnapshotFirst,
                Some(snap),
                Some((device(), SNAP_BASE)),
                now
            ),
            PullChoice::Live
        ));
        // …and the live pull fails, so assembly gets no decision at all.
        let wt = "D:/qontinui-root/qontinui-runner-wt-overage";
        let census = snapshot_of(
            vec![census_row(wt, false, Some(false))],
            now,
            chrono::Duration::seconds(30),
        );
        let s = assemble_survey(
            Some(&census),
            None,
            None,
            Some("GET …: operation timed out".to_string()),
            false,
            None,
            now,
            &SessionDirectory::empty(),
            None,
            None,
        );
        assert!(!s.coord_reachable);
        assert_eq!(s.coord_pull_source, None);
        assert_eq!(s.coord_pull_age_secs, None);
        assert_eq!(s.items.len(), 1);
        assert_eq!(s.items[0].status, "blocked");
        assert_eq!(s.items[0].reason, Some("coord-unreachable"));
        let wire = serde_json::to_value(&s).expect("survey serializes");
        assert!(wire["coord_pull_source"].is_null());
    }

    /// (6, survey half) A snapshot taken on demand is labelled
    /// "on_demand_snapshot", never "poller_snapshot".
    #[test]
    fn an_on_demand_snapshot_is_labelled_on_demand_never_poller() {
        let now = chrono::Utc::now();
        let snap = last_good(device(), SNAP_BASE, reclaim::PullTaker::OnDemand, now, 20);
        let PullChoice::Snapshot { snap, age_secs } = choose_pull(
            PullPolicy::SnapshotFirst,
            Some(snap),
            Some((device(), SNAP_BASE)),
            now,
        ) else {
            panic!("a 20 s on-demand snapshot is in bound");
        };
        let provenance = PullProvenance::of_snapshot(&snap, age_secs);
        let s = assemble_survey(
            None,
            Some((snap.pull.as_ref(), &provenance)),
            Some(snap.device_id),
            None,
            false,
            None,
            now,
            &SessionDirectory::empty(),
            None,
            None,
        );
        let wire = serde_json::to_value(&s).expect("survey serializes");
        assert_eq!(wire["coord_pull_source"], "on_demand_snapshot");
        assert_eq!(wire["coord_pull_age_secs"], 20);
        assert_eq!(
            serde_json::to_value(PullSource::of_snapshot(reclaim::PullTaker::Poller)).unwrap(),
            "poller_snapshot"
        );
    }

    /// (A1) A snapshot admitted AT the bound is reported with the age measured
    /// at selection, never past 600 — even when the survey assembles its answer
    /// 15 s later, after the census wait and the ownership walk.
    #[test]
    fn a_snapshot_admitted_at_the_bound_is_never_reported_past_600() {
        let chosen_at = chrono::Utc::now();
        let snap = last_good(
            device(),
            SNAP_BASE,
            reclaim::PullTaker::Poller,
            chosen_at,
            600,
        );
        let PullChoice::Snapshot { snap, age_secs } = choose_pull(
            PullPolicy::SnapshotFirst,
            Some(snap),
            Some((device(), SNAP_BASE)),
            chosen_at,
        ) else {
            panic!("a 600 s snapshot is in bound");
        };
        assert_eq!(age_secs, 600);
        let provenance = PullProvenance::of_snapshot(&snap, age_secs);
        let assembled_at = chosen_at + chrono::Duration::seconds(15);
        let s = assemble_survey(
            None,
            Some((snap.pull.as_ref(), &provenance)),
            Some(snap.device_id),
            None,
            false,
            None,
            assembled_at,
            &SessionDirectory::empty(),
            None,
            None,
        );
        assert!(s.coord_reachable);
        assert_eq!(s.coord_pull_age_secs, Some(600));
        let wire = serde_json::to_value(&s).expect("survey serializes");
        assert_eq!(wire["coord_pull_age_secs"], 600);
        assert_eq!(wire["coord_pull_source"], "poller_snapshot");
    }

    /// (A5) No decision reads neutrally: the arm covers an unconfigured
    /// device as well as a failed pull, so it must not claim coord was tried.
    #[test]
    fn no_coord_decision_is_worded_neutrally() {
        let clause = coord_pull_clause(None, None);
        assert_eq!(clause, "Coord decision: none, so nothing is reclaimable.");
        assert!(!clause.contains("not reached"));
    }

    // -----------------------------------------------------------------
    // Millisecond-precision age bound.
    // -----------------------------------------------------------------

    /// A last-good pull taken exactly `age_ms` milliseconds before `now`
    /// (negative = in the future).
    fn last_good_ms(now: chrono::DateTime<chrono::Utc>, age_ms: i64) -> reclaim::LastGoodPull {
        reclaim::LastGoodPull {
            taken_at: now - chrono::Duration::milliseconds(age_ms),
            ..last_good(device(), SNAP_BASE, reclaim::PullTaker::Poller, now, 0)
        }
    }

    fn choose_ms(now: chrono::DateTime<chrono::Utc>, age_ms: i64) -> PullChoice {
        choose_pull(
            PullPolicy::SnapshotFirst,
            Some(last_good_ms(now, age_ms)),
            Some((device(), SNAP_BASE)),
            now,
        )
    }

    /// Exactly 600 000 ms is in bound and reported as 600 s.
    #[test]
    fn a_snapshot_aged_exactly_600_000_ms_is_admitted_at_600_s() {
        let now = chrono::Utc::now();
        let PullChoice::Snapshot { age_secs, .. } = choose_ms(now, 600_000) else {
            panic!("600 000 ms is the bound itself and must be admitted");
        };
        assert_eq!(age_secs, 600);
    }

    /// 600 001 ms — or 600 000 ms and 1 µs — is past the bound. A
    /// whole-seconds comparison truncated it to 600 and admitted it.
    #[test]
    fn a_snapshot_aged_600_001_ms_is_refused() {
        let now = chrono::Utc::now();
        assert!(matches!(choose_ms(now, 600_001), PullChoice::Live));
        assert!(matches!(choose_ms(now, 600_999), PullChoice::Live));
        // Sub-millisecond past the bound too: a millisecond comparison
        // truncated 600 000.001 ms to 600 000 and admitted it.
        let snap = reclaim::LastGoodPull {
            taken_at: now
                - chrono::Duration::milliseconds(600_000)
                - chrono::Duration::microseconds(1),
            ..last_good_ms(now, 0)
        };
        assert!(matches!(
            choose_pull(
                PullPolicy::SnapshotFirst,
                Some(snap),
                Some((device(), SNAP_BASE)),
                now
            ),
            PullChoice::Live
        ));
    }

    /// A `taken_at` 1 ms in the future is refused. A whole-seconds comparison
    /// truncated it to 0 and admitted it.
    #[test]
    fn a_snapshot_1_ms_in_the_future_is_refused() {
        let now = chrono::Utc::now();
        assert!(matches!(choose_ms(now, -1), PullChoice::Live));
        assert!(matches!(choose_ms(now, -999), PullChoice::Live));
        // Sub-millisecond too: the future check precedes the ms truncation.
        let snap = reclaim::LastGoodPull {
            taken_at: now + chrono::Duration::microseconds(1),
            ..last_good_ms(now, 0)
        };
        assert!(matches!(
            choose_pull(
                PullPolicy::SnapshotFirst,
                Some(snap),
                Some((device(), SNAP_BASE)),
                now
            ),
            PullChoice::Live
        ));
        // …and a 0 ms snapshot is admitted, so the refusals are not vacuous.
        assert!(matches!(
            choose_ms(now, 0),
            PullChoice::Snapshot { age_secs: 0, .. }
        ));
    }

    /// The reported age is whole seconds, truncated: 599 999 ms reads 599.
    #[test]
    fn the_reported_age_is_whole_seconds_truncated() {
        let now = chrono::Utc::now();
        let PullChoice::Snapshot { age_secs, .. } = choose_ms(now, 599_999) else {
            panic!("599 999 ms is in bound");
        };
        assert_eq!(age_secs, 599);
    }

    // -----------------------------------------------------------------
    // End-to-end: `survey()` against a recording loopback coord.
    // -----------------------------------------------------------------

    /// A loopback "coord" that records the path of every request it receives
    /// and answers each one `503`, so a test can see which coord routes a
    /// survey dialled — and a live reclaim pull against it always fails.
    async fn recording_coord() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let base = format!("http://{}", listener.local_addr().expect("local addr"));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let recorder = recorder.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16 * 1024];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]);
                    if let Some(path) = head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                    {
                        recorder
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(path.to_string());
                    }
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\
                              connection: close\r\n\r\n",
                        )
                        .await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (base, seen)
    }

    fn reclaim_pulls_seen(seen: &std::sync::Mutex<Vec<String>>) -> usize {
        seen.lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|p| p.starts_with("/coord/worktree-reclaim/"))
            .count()
    }

    /// Point the isolated ambient at `base` as coord and at `device()` as
    /// this machine, and prove `survey()` would resolve exactly that key —
    /// otherwise the seeded snapshot could never match and the tests below
    /// would pass for the wrong reason.
    fn point_ambient_at(amb: &crate::test_env::IsolatedAmbient, base: &str) {
        std::env::set_var("COORD_HTTP_URL", base);
        amb.write_machine_json(&format!("{{\"device_id\":\"{}\"}}", device()));
        assert_eq!(census::load_device_id_pub(), Some(device()));
        assert_eq!(
            qontinui_runner_lib::profiles::connected_coord_base().as_deref(),
            Some(base),
            "connected_coord_base() must resolve the COORD_HTTP_URL arm under the fixture"
        );
    }

    /// SnapshotFirst, end to end: with an in-bound last-good pull seeded for
    /// the `(device_id, coord_base)` the survey resolves, the answer's coord
    /// half comes from that snapshot and NO reclaim pull reaches coord. The
    /// coord here fails every request, so a live pull would read unreachable.
    // The `current_thread` flavor is spelled out explicitly because the
    // store's read counter (`reclaim::last_good_pull_reads_on_this_thread`)
    // is thread-local and requires it: the counter sees the survey's read
    // only when the survey runs on this test's thread. Under `multi_thread`
    // the survey could run on a worker and the counter would be blind.
    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_first_survey_serves_the_seeded_pull_and_makes_no_live_pull() {
        let amb = crate::test_env::isolated_ambient();
        let _pull_lock = reclaim::LAST_GOOD_PULL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reclaim::reset_last_good_pull_for_test();
        let (base, seen) = recording_coord().await;
        point_ambient_at(&amb, &base);
        let wt = "D:/qontinui-root/qontinui-runner-wt-snapshot-e2e";
        census::publish_census_for_test(census_req(vec![census_row(wt, false, Some(false))]));

        let taken_at = chrono::Utc::now() - chrono::Duration::seconds(42);
        reclaim::seed_last_good_pull_for_test(reclaim::LastGoodPull {
            device_id: device(),
            coord_base: base.clone(),
            pull: std::sync::Arc::new(pull_with(vec![instruction(wt)])),
            taken_at,
            taker: reclaim::PullTaker::Poller,
        });

        let reads_before = reclaim::last_good_pull_reads_on_this_thread();
        let s = survey(SurveyQuery::default(), PullPolicy::SnapshotFirst)
            .await
            .expect("survey must always answer");

        assert!(
            reclaim::last_good_pull_reads_on_this_thread() > reads_before,
            "SnapshotFirst must consult the store (keeps the LiveOnly test non-vacuous)"
        );
        assert_eq!(
            reclaim_pulls_seen(&seen),
            0,
            "an in-bound snapshot must be served with NO live reclaim pull; coord saw {:?}",
            seen.lock().unwrap_or_else(|e| e.into_inner())
        );
        assert!(s.coord_reachable, "the snapshot is an answered decision");
        assert_eq!(s.coord_pull_source, Some(PullSource::PollerSnapshot));
        assert_eq!(s.coord_pull_taken_at, Some(taken_at.to_rfc3339()));
        let age = s.coord_pull_age_secs.expect("a snapshot carries its age");
        // Selection happens inside the survey, so the age is at least the
        // seeded 42 s and at most the elapsed time once it returns — a
        // bound that holds however long a loaded box takes.
        let elapsed_after = (chrono::Utc::now() - taken_at).num_seconds() as u64;
        assert!(
            (42..=elapsed_after).contains(&age),
            "age at selection must be in 42..={elapsed_after} s, got {age}"
        );
        // The store was not overwritten by a live pull.
        let after = reclaim::last_good_pull().expect("the seeded pull is still there");
        assert_eq!(after.taken_at, taken_at);
        assert_eq!(after.taker, reclaim::PullTaker::Poller);
        reclaim::reset_last_good_pull_for_test();
    }

    /// LiveOnly (`reclaim_now`, the removal path) never READS the last-good
    /// store — not merely "does not use it". Seeded with a fresh, matching
    /// snapshot that SnapshotFirst would serve, a LiveOnly survey against a
    /// failing coord must make a live pull and read unreachable. Removing the
    /// short-circuit in `survey` turns the read-count assertion red; removing
    /// `choose_pull`'s early return as well turns the answer assertions red.
    // The `current_thread` flavor is spelled out explicitly because the
    // store's read counter (`reclaim::last_good_pull_reads_on_this_thread`)
    // is thread-local and requires it: the counter sees the survey's read
    // only when the survey runs on this test's thread. Under `multi_thread`
    // the survey could run on a worker and the counter would be blind.
    #[tokio::test(flavor = "current_thread")]
    async fn live_only_survey_never_reads_the_last_good_store() {
        let amb = crate::test_env::isolated_ambient();
        let _pull_lock = reclaim::LAST_GOOD_PULL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reclaim::reset_last_good_pull_for_test();
        let (base, seen) = recording_coord().await;
        point_ambient_at(&amb, &base);
        let wt = "D:/qontinui-root/qontinui-runner-wt-live-only-e2e";
        census::publish_census_for_test(census_req(vec![census_row(wt, false, Some(false))]));

        let taken_at = chrono::Utc::now() - chrono::Duration::seconds(5);
        reclaim::seed_last_good_pull_for_test(reclaim::LastGoodPull {
            device_id: device(),
            coord_base: base.clone(),
            pull: std::sync::Arc::new(pull_with(vec![instruction(wt)])),
            taken_at,
            taker: reclaim::PullTaker::Poller,
        });

        let reads_before = reclaim::last_good_pull_reads_on_this_thread();
        let s = survey(SurveyQuery::default(), PullPolicy::LiveOnly)
            .await
            .expect("survey must always answer");

        assert_eq!(
            reclaim::last_good_pull_reads_on_this_thread(),
            reads_before,
            "LiveOnly must never read the last-good store"
        );
        assert_eq!(
            reclaim_pulls_seen(&seen),
            1,
            "LiveOnly must make exactly one live reclaim pull; coord saw {:?}",
            seen.lock().unwrap_or_else(|e| e.into_inner())
        );
        assert!(
            !s.coord_reachable,
            "the live pull failed, so the answer must not rest on the seeded snapshot"
        );
        assert_eq!(s.coord_pull_source, None);
        assert_eq!(s.coord_pull_taken_at, None);
        assert_eq!(s.coord_pull_age_secs, None);
        reclaim::reset_last_good_pull_for_test();
    }
}
