//! Weekly-usage-aware Claude account selection.
//!
//! [`pick_best_account`] picks an effective Claude config dir from the
//! configured `claude_config_dirs`, using one of four ranking strategies
//! depending on `account_selection_mode`:
//!
//! - `WeightedRandom` (the default) and `AlternatingHandoff`: see "Handoff
//!   strategies" below. `WeightedRandom` draws at spawn time too, so a burst
//!   of spawns spreads across the under-pace accounts; at spawn time
//!   `AlternatingHandoff` picks exactly as `HighestExpectedUsage` does (its
//!   "account 1").
//! - `HighestExpectedUsage`: among accounts that are **not** in
//!   a rate-limit cooldown, not exhausted, AND currently under their expected
//!   linear pace (actual 7-day utilization < expected utilization at this
//!   point in the billing window), picks the one with the **highest expected
//!   utilization** — see [`super::config::usage_rank_highest_expected`]. An
//!   account at or over its expected pace is never selected by this tier; an
//!   exhausted account never is either.
//! - `LeastUsage`: ranks by [`super::config::usage_rank`] and
//!   [`super::config::cmp_rank`], mirroring the Terminal "best account" picker
//!   (`compareByUsageHeadroom` in `src/components/settings/types.ts`).
//!   **The rule is use-it-or-lose-it.** Unused weekly capacity expires at the
//!   account's reset and does not roll over, so the account worth burning is
//!   the one whose spare capacity is about to be lost — *not* the emptiest
//!   one, whose runway is in no danger. Concretely: among accounts under
//!   their projected pace, the one whose 7-day window is furthest along wins.
//!   Ranking key, in order (see [`super::config::PaceRank`] for the tier
//!   keys):
//!   1. `exhausted` — the dominating tier. An out-of-tokens / rejected
//!      account is deprioritized no matter how favourable its pace key; a
//!      fully-used account whose window is nearly over still has nothing
//!      left to burn.
//!   2. Pace **tier**: under-pace (`usage_delta < 0`) before unknown (no
//!      usable pace signal) before over-pace (`usage_delta >= 0`).
//!   3. Within a tier only, that tier's own key in its own direction:
//!      - under-pace → `expected` **DESCENDING** (use-it-or-lose-it);
//!      - unknown → raw `utilization` ascending (unchanged behaviour for the
//!        population that never had a pace signal);
//!      - over-pace → the **ratio** `utilization / expected` ASCENDING. A
//!        ratio, not a difference: a difference is not comparable across
//!        accounts at different points in their windows, since +5 points over
//!        at 10% expected is far more over-pace than +5 points over at 80%
//!        expected, yet a difference scores the two identically.
//!
//! The co-pilot relays its planning prompt through this picker, so it chooses
//! the same account a human would when opening a new session.
//!
//! Selection order (both modes share this shape; only the "best among
//! available" step differs):
//! 1. Among non-cooled accounts with a fresh, qualifying usage sample, the
//!    best by the active mode's ranking.
//! 2. If no non-cooled account has a qualifying sample (cold start / stale
//!    snapshot / — for `HighestExpectedUsage` — every account at-or-over
//!    pace), the first non-cooled account that is not *known-exhausted* (per
//!    the last sample, with a longer staleness tolerance); if every available
//!    account is known-exhausted, the first non-cooled. The single-account
//!    case resolves here — the one account is simply pinned.
//! 3. If every account is cooled, the one with the **shortest remaining
//!    cooldown** (closest to expiry).
//!
//! The usage signal comes from a cached snapshot, never an inline probe: the
//! probe endpoint (`ai_provider::usage_probe::probe_account_usage`) self-rate-
//! limits, so probing on the hot path would give the worst signal exactly
//! when it matters most. The snapshot is refreshed off the hot path — at
//! startup and periodically (see `main.rs`), and opportunistically whenever
//! the Settings/Terminal `check_accounts_usage` command or the
//! `/analytics/account-usage` route runs — via
//! [`super::config::record_account_usage`].
//!
//! Cooldown state is mutated by the inference path itself: when a 429 hits,
//! `claude_api`/`claude_api_warm` parse the `Retry-After` header and call
//! [`super::config::mark_account_rate_limited_with_duration`]. The CLI
//! subprocess path uses [`super::config::mark_account_rate_limited`] with
//! the default 5-minute cooldown (no header source on stdout).
//!
//! [`pick_best_account`] is a no-op when `account_selection_mode == Manual`
//! or no accounts are configured.
//!
//! # Handoff strategies
//!
//! A *handoff* is a token-exhausted session moving to another account
//! ([`pick_migration_target`]). Both strategies consider only the accounts
//! that are under their expected pace (actual 7-day utilization < expected),
//! usable, out of cooldown and logged in — see
//! [`super::config::under_pace_shortfall`]:
//!
//! - `WeightedRandom`: each account's weight is `expected * (expected -
//!   actual)`. The weights are laid end to end as ranges from 0 to their sum,
//!   and a uniform draw in that span picks the account whose range holds it
//!   ([`weighted_pick`]).
//! - `AlternatingHandoff`: the accounts are sorted by expected usage, highest
//!   first. Handoffs alternate between the first account and each of the
//!   others in turn — 1,2,1,3,1,4,1,2,... — continuing from the handoffs of
//!   the last [`HANDOFF_WINDOW`], kept in an in-memory ledger; with none in the
//!   window the first account gets it ([`alternating_pick`]). "In turn" is
//!   least-recently-served first, so an account whose rank moves mid-cycle is
//!   neither served twice nor skipped. The ledger lives in this process, so a
//!   runner restart starts the sequence over.
//!
//! With no account under pace both fall back to the cross-mode ranking
//! [`pick_target_from`] uses. Every handoff in every mode is recorded in the
//! ledger, so switching to `AlternatingHandoff` continues from real history.

use super::config::{cmp_rank, UsageRank};
use crate::claude_session::federation::derive_account_name;
use crate::settings::{self, AccountSelectionMode};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::info;

/// How far back [`AccountSelectionMode::AlternatingHandoff`] looks at earlier
/// handoffs.
pub const HANDOFF_WINDOW: Duration = Duration::from_secs(3 * 3600);

/// Handoffs as `(when, target config dir)`, oldest first, pruned to
/// [`HANDOFF_WINDOW`] whenever it is read. `Instant` is monotonic, so a wall
/// clock step neither drops nor keeps entries wrongly.
static HANDOFFS: Mutex<VecDeque<(Instant, String)>> = Mutex::new(VecDeque::new());

/// How far back [`pick_migration_target`] counts handoffs to a target as its
/// current burst load. One hour: on 2026-11-12 each herded target ran dry
/// about an hour after a burst of ~25 sessions landed on it.
pub const BURST_WINDOW: Duration = Duration::from_secs(3600);

/// Handoffs one target may take inside [`BURST_WINDOW`] before
/// [`pick_migration_target`] prefers another usable target. Counted from the
/// ledger, so it covers in-flight migrations (recorded at pick time) as well as
/// finished ones; a migration that never ran is withdrawn
/// ([`unrecord_handoff`]) and stops counting.
pub const BURST_CAP: usize = 3;

// The ledger is pruned at HANDOFF_WINDOW, so a burst window longer than it
// would silently count fewer handoffs than it claims to.
const _: () = assert!(BURST_WINDOW.as_secs() <= HANDOFF_WINDOW.as_secs());

/// Pin the most-available Claude config dir as the effective account for the
/// current process. Call this once at the start of each logical unit of AI
/// work (workflow run, prompt-home submission, AI chat session) — *not* per
/// call, so warm-provider prompt-cache locality is preserved within a unit.
///
/// No-op when:
///   - account selection mode is `Manual`
///   - no accounts are configured
///
/// With a single configured account it simply pins that account (so the
/// effective config dir resolves even for users who never set a manual
/// `config_dir`). With several, selection prefers (per the active mode) the
/// non-cooled, non-exhausted account either first in the use-it-or-lose-it
/// `cmp_rank` order (`LeastUsage`) or, among those under pace, with the highest expected usage
/// (`HighestExpectedUsage` and `AlternatingHandoff`; or a weighted draw under
/// `WeightedRandom`, the default); falls back to first-non-cooled
/// (cold start), then to the soonest-to-expire cooldown when every account is
/// rate-limited. Full key: the module doc.
///
/// Returns the dir it chose — THIS caller's pick, which a spawn carries as
/// [`AccountChoice::Picked`](super::config::AccountChoice::Picked) into
/// [`get_effective_config_dir_for`](super::config::get_effective_config_dir_for)
/// instead of reading `RESOLVED_CONFIG_DIR` back. The global is still written
/// for the display and status readers that want "the latest pick", but under
/// `WeightedRandom` a concurrent sibling's pick can overwrite it between this
/// pick and any later read, so a spawn must never take its account from there.
///
/// Returns `None`, publishing nothing, when a model gateway is declared, the
/// effective mode is `Manual`, no dirs are configured, or no account is
/// credential-valid.
pub fn pick_best_account() -> Option<String> {
    let (mode, config_dirs) = pickable_roster()?;

    let chosen = match mode {
        AccountSelectionMode::WeightedRandom => {
            let candidates = under_pace_candidates(&config_dirs, |d| {
                super::oauth_refresh::has_valid_credentials(d)
                    && !super::config::is_account_cooled_down(d)
            });
            weighted_pick(&candidates, rand::random::<f64>()).or_else(|| {
                pick_from_highest_expected(
                    &config_dirs,
                    |d| super::oauth_refresh::has_valid_credentials(d),
                    |d| super::config::is_account_cooled_down(d),
                    |d| super::config::usage_rank_highest_expected(d),
                    |d| super::config::account_known_exhausted(d),
                    |d| super::config::time_until_cooled_down(d),
                )
            })
        }
        // At spawn time the alternating strategy's "account 1" is exactly the
        // highest-expected pick; the alternation applies to handoffs.
        AccountSelectionMode::HighestExpectedUsage | AccountSelectionMode::AlternatingHandoff => {
            pick_from_highest_expected(
                &config_dirs,
                |d| super::oauth_refresh::has_valid_credentials(d),
                |d| super::config::is_account_cooled_down(d),
                |d| super::config::usage_rank_highest_expected(d),
                |d| super::config::account_known_exhausted(d),
                |d| super::config::time_until_cooled_down(d),
            )
        }
        AccountSelectionMode::LeastUsage => pick_from(
            &config_dirs,
            |d| super::oauth_refresh::has_valid_credentials(d),
            |d| super::config::is_account_cooled_down(d),
            |d| super::config::usage_rank(d),
            |d| super::config::account_known_exhausted(d),
            |d| super::config::time_until_cooled_down(d),
        ),
        AccountSelectionMode::Manual => unreachable!("returned above"),
    };

    publish_pick(chosen)
}

/// The mode and roster an auto pick chooses from, or `None` when nothing may be
/// picked: a model gateway is declared, the effective mode is `Manual`, or no
/// dirs are configured. Shared by [`pick_best_account`] and
/// [`first_credentialed_account`] so the two cannot disagree on when a pick
/// applies.
fn pickable_roster() -> Option<(AccountSelectionMode, Vec<String>)> {
    // Subscription accounts are off while a model gateway is declared: there
    // is nothing to pick between (`crate::model_gateway`).
    if crate::model_gateway::gateway_declared() {
        return None;
    }
    // The EFFECTIVE mode — the local roster/settings mode resolved against the
    // fleet's `account_selection_mode` policy and this machine's pin — never
    // the raw settings field: the spawn path (`config::get_effective_config_dir`)
    // and the per-device account report read the same resolver, so the picker
    // cannot rotate under one mode while the spawn honours another.
    let mode = crate::claude_accounts::effective_selection_mode();
    if mode == AccountSelectionMode::Manual {
        return None;
    }

    let config_dirs = settings::get_claude_config_dirs();
    if config_dirs.is_empty() {
        return None;
    }
    Some((mode, config_dirs))
}

/// The first roster dir that holds live credentials: whether
/// [`pick_best_account`] would find an account, without picking one. It
/// publishes nothing, draws nothing and logs no pick, so a readiness read never
/// moves the displayed account.
///
/// `Some` exactly when [`pick_best_account`] would answer `Some`: every mode
/// filters on `has_valid_credentials` alone and falls back to a cooled or
/// exhausted account rather than to none. WHICH dir comes back is not the pick,
/// so a spawn must never run under this one.
///
/// Like any credential check, it can start a deduplicated, backed-off background
/// token refresh for a login near or past expiry.
pub(crate) fn first_credentialed_account() -> Option<String> {
    let (_mode, config_dirs) = pickable_roster()?;
    config_dirs
        .into_iter()
        .find(|d| super::oauth_refresh::has_valid_credentials(d))
}

/// Publish one pick to `RESOLVED_CONFIG_DIR` and hand the SAME value back to
/// the caller — the seam that makes "the returned value is the published
/// value" true by construction rather than by a second read of the global.
///
/// Logs every pick, naming the dir it returns. It used to log only when the
/// pick differed from the global, so under `WeightedRandom` a repeated draw
/// was silent and a spread count taken from the log undercounted.
fn publish_pick(chosen: Option<String>) -> Option<String> {
    let dir = chosen?;
    info!(
        config_dir = %dir,
        "pick_best_account: selecting '{}'",
        short_label(&dir)
    );
    super::config::set_resolved_config_dir(Some(dir.clone()));
    Some(dir)
}

/// Pure selection core, parameterised over the cooldown/usage/expiry lookups
/// so it can be unit-tested without the global settings + state singletons.
///
/// `has_valid_creds` / `is_cooled` / `usage` / `known_exhausted` / `remaining`
/// mirror the `super::oauth_refresh` + `super::config` helpers.
/// `has_valid_creds` is the highest-precedence filter — an account without
/// live credentials is never selectable (it would 401 the moment a `claude`
/// subprocess spawns under it), so it is excluded from BOTH the non-cooled
/// ranking and the all-cooled fallback. `usage` returns the
/// [`UsageRank`] — `exhausted` plus the account's pace tier and that tier's own
/// key — for accounts with a *fresh* sample, and the ranked arm orders them
/// with [`cmp_rank`], never field by field. `known_exhausted` reports the
/// last-seen exhaustion with a longer staleness tolerance, used only by the
/// cold-start fallback. Returns the chosen config dir, or `None` when
/// `config_dirs` is empty OR no dir has valid credentials.
fn pick_from<'a>(
    config_dirs: &'a [String],
    has_valid_creds: impl Fn(&str) -> bool,
    is_cooled: impl Fn(&str) -> bool,
    usage: impl Fn(&str) -> Option<UsageRank>,
    known_exhausted: impl Fn(&str) -> bool,
    remaining: impl Fn(&str) -> Option<Duration>,
) -> Option<String> {
    // Validity filter ABOVE cooldown: never select an account without live
    // credentials. With none valid, return `None` — the caller leaves the
    // resolved dir unchanged and the spawn path fails loud (see
    // `agent_runtime::run_continuation_terminal` / `spawn_claude_child`).
    let valid: Vec<&'a String> = config_dirs.iter().filter(|d| has_valid_creds(d)).collect();
    if valid.is_empty() {
        return None;
    }

    let available: Vec<&'a String> = valid.iter().filter(|d| !is_cooled(d)).copied().collect();

    if !available.is_empty() {
        // Among available accounts that have a fresh usage sample, pick the
        // best by `cmp_rank`: a usable account always beats an exhausted one
        // (out of tokens / rejected) regardless of pace, then the pace tier
        // (under-pace → unknown → over-pace), then that tier's own key.
        // Within under-pace that key is `expected` DESCENDING — the window
        // furthest along wins, because its unused capacity expires at the
        // reset and does not roll over. Within over-pace it is the RATIO
        // `utilization / expected` ascending, not the difference: a difference
        // is not comparable across accounts at different points in their
        // windows.
        let best = available
            .iter()
            .filter_map(|d| usage(d).map(|rank| (*d, rank)))
            .min_by(|a, b| cmp_rank(&a.1, &b.1))
            .map(|(d, _)| d.clone());
        return best
            // Cold start / stale snapshot (no fresh ranks): prefer the first
            // available account NOT known-exhausted, so we don't pin a
            // recently-maxed-out account just because it isn't in cooldown
            // (the usage probe's 429 doesn't set an inference cooldown).
            .or_else(|| {
                available
                    .iter()
                    .find(|d| !known_exhausted(d))
                    .map(|d| (*d).clone())
            })
            // Everything available is known-exhausted (or unknown): fall back
            // to the first available so we always return something.
            .or_else(|| available.first().map(|d| (*d).clone()));
    }

    // All (credential-valid) accounts cooled: pick the valid one with the
    // shortest remaining cooldown. Restricting to `valid` matters — a
    // credential-less dir has no cooldown entry (`remaining` → `None` →
    // `Duration::ZERO`) and would otherwise win the `min` precisely when every
    // authenticated account is rate-limited.
    valid
        .iter()
        .min_by_key(|d| remaining(d).unwrap_or(Duration::ZERO))
        .map(|d| (*d).clone())
}

/// Pure selection core for `AccountSelectionMode::HighestExpectedUsage`,
/// parameterised exactly like [`pick_from`] except for the `usage` closure:
/// here it returns `Some(expected_utilization)` only for an account that
/// qualifies for the primary tier — usable AND currently under its expected
/// pace (mirrors [`super::config::usage_rank_highest_expected`]) — and `None`
/// for everything else (exhausted, at-or-over pace, or no fresh sample).
///
/// Because a `None` from `usage` is indistinguishable here from "no sample",
/// an over-pace or exhausted account is never chosen by the primary ranking —
/// it can only be picked up by the same cold-start / all-known-exhausted
/// fallback tail [`pick_from`] uses, exactly the "should not be selected
/// [when a better option exists]" behaviour this mode calls for.
///
/// Credential validity and cooldown filtering, and the cold-start / all-
/// cooled fallback tail, are identical to [`pick_from`] — only the "best
/// among available" step differs (highest `expected_utilization` wins here,
/// vs. lowest `(exhausted, headroom)` there).
fn pick_from_highest_expected<'a>(
    config_dirs: &'a [String],
    has_valid_creds: impl Fn(&str) -> bool,
    is_cooled: impl Fn(&str) -> bool,
    usage: impl Fn(&str) -> Option<f64>,
    known_exhausted: impl Fn(&str) -> bool,
    remaining: impl Fn(&str) -> Option<Duration>,
) -> Option<String> {
    let valid: Vec<&'a String> = config_dirs.iter().filter(|d| has_valid_creds(d)).collect();
    if valid.is_empty() {
        return None;
    }

    let available: Vec<&'a String> = valid.iter().filter(|d| !is_cooled(d)).copied().collect();

    if !available.is_empty() {
        // Among available accounts under their expected pace, the one with
        // the highest expected utilization wins.
        let best = available
            .iter()
            .filter_map(|d| usage(d).map(|expected| (*d, expected)))
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(d, _)| d.clone());
        return best
            // No account qualified (none under pace, or cold start / stale
            // snapshot): prefer the first available account NOT
            // known-exhausted, same fallback as `pick_from`.
            .or_else(|| {
                available
                    .iter()
                    .find(|d| !known_exhausted(d))
                    .map(|d| (*d).clone())
            })
            .or_else(|| available.first().map(|d| (*d).clone()));
    }

    // All (credential-valid) accounts cooled: shortest remaining cooldown.
    valid
        .iter()
        .min_by_key(|d| remaining(d).unwrap_or(Duration::ZERO))
        .map(|d| (*d).clone())
}

/// Pick the account a token-exhausted session should MIGRATE to: the best
/// [`cmp_rank`]-ranked account among the configured dirs, excluding the
/// exhausted source dir. Same use-it-or-lose-it rule as spawn-time selection
/// — among accounts under their projected pace, the one furthest through its
/// 7-day window, whose spare capacity expires soonest — so a migration does
/// not undo the choice [`pick_best_account`] would have made.
///
/// Unlike [`pick_best_account`] (spawn-time selection, which must always pin
/// *something*), migration is optional work — moving a session onto another
/// exhausted or cooldown'd account gains nothing, so this returns `None`
/// instead of a least-bad fallback. Does NOT touch the global resolved dir;
/// the caller pins the choice per-spawn via `CLAUDE_CONFIG_DIR`.
///
/// Also unlike [`pick_best_account`], this is NOT gated on
/// `account_selection_mode == LeastUsage`: the migration feature has its own
/// settings switch (`claude_cli.auto_migrate_on_token_exhaustion`), and a
/// Manual-mode operator who triggers a manual migration still wants a target.
///
/// Under `WeightedRandom` and `AlternatingHandoff` the target is chosen by
/// that strategy (module doc, "Handoff strategies") and the ranking above is
/// only the fallback for when no account is under pace. The pick is recorded
/// in the handoff ledger under the same lock that read it, so a burst of
/// concurrent handoffs each sees the ones before it. A migration that fails or
/// is refused after the pick is withdrawn from the ledger by its caller
/// ([`unrecord_handoff`]).
///
/// **Burst spreading.** The usage snapshot cannot see the sessions a burst has
/// just sent to a target — they have spent nothing yet — so ranking on it alone
/// sends a whole burst to one account (2026-11-12: 26, 19 and 14 migrations to
/// three successive targets, each of which then ran dry). Every strategy above
/// therefore runs over [`spread_pool`]: the usable targets with fewer than
/// [`BURST_CAP`] handoffs inside [`BURST_WINDOW`], or, once every usable
/// target is at the cap, the least-loaded ones — so a burst round-robins
/// rather than strands. Traffic under the cap is unaffected. When the pool
/// holds no under-pace account, the fallback ranking below orders it by
/// `usage_rank` (how far over its pace each account runs), so the account
/// furthest over pace is the last RANKED one a burst reaches; an account
/// with no fresh usage sample is reached only after every ranked one.
///
/// `exclude_dir` (the session's own account) is excluded as a PATH
/// ([`migration_candidates`]), not as a string, so a source spelled
/// differently from its roster entry is never picked as its own target.
pub fn pick_migration_target(exclude_dir: &str) -> Option<String> {
    let all_dirs = migration_candidates(settings::get_claude_config_dirs(), exclude_dir);

    let mut ledger = HANDOFFS.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    prune_handoffs(&mut ledger, now);
    let loads = burst_loads(&ledger, now);
    // One usability read per dir, shared by the spreading, the under-pace
    // pick and the fallback ranking.
    let usable: std::collections::HashSet<&str> = all_dirs
        .iter()
        .map(String::as_str)
        .filter(|d| {
            super::oauth_refresh::has_valid_credentials(d)
                && !super::config::is_account_cooled_down(d)
                && !super::config::account_known_exhausted(d)
        })
        .collect();
    let config_dirs = spread_pool(
        &all_dirs,
        |d| usable.contains(d),
        |d| loads.get(d).copied().unwrap_or(0),
        BURST_CAP,
    );
    if !usable.is_empty() && config_dirs.len() < usable.len() {
        info!(
            pool = config_dirs.len(),
            usable = usable.len(),
            "pick_migration_target: burst spreading narrowed the target pool"
        );
    }
    let under = under_pace_candidates(&config_dirs, |d| usable.contains(d));
    let chosen = choose_handoff_target(
        crate::claude_accounts::effective_selection_mode(),
        &under,
        ledger.iter().map(|(_, d)| d.as_str()),
        rand::random::<f64>(),
    )
    .or_else(|| {
        // Rank over the same usability read the pool was built from: a
        // re-read here could find every pool member flipped unusable and
        // refuse while capped usable targets outside the pool remain.
        pick_target_from(
            &config_dirs,
            |d| usable.contains(d),
            |_| false,
            super::config::usage_rank,
            |_| false,
        )
    });
    if let Some(dir) = &chosen {
        ledger.push_back((now, dir.clone()));
    }
    chosen
}

/// Pure: the roster minus every entry naming the same account as
/// `exclude_dir`, compared as paths
/// ([`crate::terminal::migration_identity::same_config_dir`] — the comparison
/// `account_migration::target_is_current_account` refuses with). A string
/// compare let an auto-pick name the source account under another spelling
/// (a trailing slash, `\` vs `/`, letter case on Windows), which both
/// migration doors then refused instead of picking another account (round-20
/// review A6).
fn migration_candidates(roster: Vec<String>, exclude_dir: &str) -> Vec<String> {
    roster
        .into_iter()
        .filter(|d| !crate::terminal::migration_identity::same_config_dir(d, exclude_dir))
        .collect()
}

/// The strategy half of [`pick_migration_target`], free of globals: `under`
/// is the eligible under-pace accounts sorted by expected usage (highest
/// first), `recent` the targets of the handoffs in the window, oldest first,
/// and `roll` a uniform draw in `[0, 1)`. `None` for a mode with no handoff
/// strategy of its own, or when no account is under pace — the caller then
/// falls back to the cross-mode ranking.
fn choose_handoff_target<'a>(
    mode: AccountSelectionMode,
    under: &[UnderPace],
    recent: impl DoubleEndedIterator<Item = &'a str> + Clone,
    roll: f64,
) -> Option<String> {
    match mode {
        AccountSelectionMode::WeightedRandom => weighted_pick(under, roll),
        AccountSelectionMode::AlternatingHandoff => alternating_pick(under, recent),
        AccountSelectionMode::Manual
        | AccountSelectionMode::LeastUsage
        | AccountSelectionMode::HighestExpectedUsage => None,
    }
}

/// Record a handoff whose target the caller chose itself (an explicit
/// migration target), so [`AccountSelectionMode::AlternatingHandoff`] sees it.
pub fn record_handoff(config_dir: &str) {
    let mut ledger = HANDOFFS.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    prune_handoffs(&mut ledger, now);
    ledger.push_back((now, config_dir.to_string()));
}

/// Withdraw the most recent handoff to `config_dir`: the migration it was
/// recorded for failed, so the session never reached that account and the
/// alternation must not count it.
pub fn unrecord_handoff(config_dir: &str) {
    let mut ledger = HANDOFFS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = ledger.iter().rposition(|(_, d)| d == config_dir) {
        ledger.remove(i);
    }
}

/// Handoffs per target inside [`BURST_WINDOW`] ending at `now`.
fn burst_loads(
    ledger: &VecDeque<(Instant, String)>,
    now: Instant,
) -> std::collections::HashMap<String, usize> {
    let mut loads = std::collections::HashMap::new();
    for (at, dir) in ledger {
        if now.saturating_duration_since(*at) <= BURST_WINDOW {
            *loads.entry(dir.clone()).or_insert(0) += 1;
        }
    }
    loads
}

/// The burst-spreading pool [`pick_migration_target`] chooses from, free of
/// globals. Of the `config_dirs` that pass `usable`, those whose `load` is
/// below `cap`, in roster order; when every usable dir is at or over the cap,
/// the usable dirs sharing the lowest load (a round-robin, never a refusal —
/// refusing would leave the session on the limit menu). With nothing usable,
/// `config_dirs` unchanged, so the caller's own `None` path still decides.
fn spread_pool(
    config_dirs: &[String],
    usable: impl Fn(&str) -> bool,
    load: impl Fn(&str) -> usize,
    cap: usize,
) -> Vec<String> {
    let usable: Vec<&String> = config_dirs.iter().filter(|d| usable(d)).collect();
    if usable.is_empty() {
        return config_dirs.to_vec();
    }
    let under: Vec<String> = usable
        .iter()
        .filter(|d| load(d) < cap)
        .map(|d| (*d).clone())
        .collect();
    if !under.is_empty() {
        return under;
    }
    let min = usable.iter().map(|d| load(d)).min().unwrap_or(0);
    usable
        .into_iter()
        .filter(|d| load(d) == min)
        .cloned()
        .collect()
}

fn prune_handoffs(ledger: &mut VecDeque<(Instant, String)>, now: Instant) {
    while ledger
        .front()
        .is_some_and(|(at, _)| now.saturating_duration_since(*at) > HANDOFF_WINDOW)
    {
        ledger.pop_front();
    }
}

/// One account under its expected pace: `(config dir, expected utilization,
/// shortfall = expected - actual)`.
type UnderPace = (String, f64, f64);

/// The accounts among `config_dirs` that pass `eligible` and are under their
/// expected pace ([`super::config::under_pace_shortfall`]), sorted by
/// expected usage, highest first (stable, so ties keep roster order).
fn under_pace_candidates(
    config_dirs: &[String],
    eligible: impl Fn(&str) -> bool,
) -> Vec<UnderPace> {
    let mut under: Vec<UnderPace> = config_dirs
        .iter()
        .filter(|d| eligible(d))
        .filter_map(|d| {
            super::config::under_pace_shortfall(d)
                .map(|(expected, shortfall)| (d.clone(), expected, shortfall))
        })
        .collect();
    sort_by_expected_desc(&mut under);
    under
}

fn sort_by_expected_desc(under: &mut [UnderPace]) {
    under.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
}

/// `WeightedRandom`: each candidate's weight is `expected * shortfall`; the
/// weights are laid end to end from 0, and `roll` (uniform in `[0, 1)`)
/// scaled to their sum picks the candidate whose range holds it. `None` when
/// there is no candidate or every weight is zero.
fn weighted_pick(candidates: &[UnderPace], roll: f64) -> Option<String> {
    let weights: Vec<f64> = candidates
        .iter()
        .map(|(_, expected, shortfall)| (expected * shortfall).max(0.0))
        .collect();
    let total: f64 = weights.iter().sum();
    if !(total > 0.0) {
        return None;
    }
    let point = roll.clamp(0.0, 1.0) * total;
    let mut end = 0.0;
    for ((dir, _, _), w) in candidates.iter().zip(&weights) {
        end += w;
        if point < end {
            return Some(dir.clone());
        }
    }
    // `roll` at the top of its range: the last account with a weight.
    candidates
        .iter()
        .zip(&weights)
        .rev()
        .find(|(_, w)| **w > 0.0)
        .map(|((dir, _, _), _)| dir.clone())
}

/// `AlternatingHandoff`: `candidates` sorted by expected usage, highest first
/// (account 1 first); `recent` the targets of the handoffs in the window,
/// oldest first. Account 1 gets every other handoff; the ones between go to
/// the other accounts in turn: 1,2,1,3,1,4,1,2,... With no handoff in the
/// window, account 1.
///
/// "In turn" is the other account served least recently, an account never
/// served in the window first and in rank order. With a stable ranking that
/// is exactly 2,3,4,2,...; when ranks move mid-cycle it still serves each
/// account once before any account twice.
fn alternating_pick<'a>(
    candidates: &[UnderPace],
    recent: impl DoubleEndedIterator<Item = &'a str> + Clone,
) -> Option<String> {
    let (first, others) = candidates.split_first()?;
    let first = first.0.as_str();
    let Some(last) = recent.clone().next_back() else {
        return Some(first.to_string());
    };
    // The previous handoff went elsewhere (or nothing else qualifies): back
    // to account 1.
    if last != first || others.is_empty() {
        return Some(first.to_string());
    }
    // It went to account 1: the other account served least recently.
    let last_served = |dir: &str| {
        recent
            .clone()
            .enumerate()
            .filter(|(_, d)| *d == dir)
            .map(|(i, _)| i)
            .last()
    };
    others
        .iter()
        .min_by_key(|(dir, _, _)| match last_served(dir) {
            None => (0, 0),
            Some(i) => (1, i),
        })
        .map(|(dir, _, _)| dir.clone())
}

/// Pure core of [`pick_migration_target`], parameterised like [`pick_from`]
/// so it can be unit-tested without the settings/state singletons. Requires
/// the chosen dir to have live credentials, be out of cooldown, and not be
/// known-exhausted; ranks the survivors with a fresh usage sample through the
/// **one shared** [`cmp_rank`] — under-pace first, ordered by `expected`
/// descending so the capacity closest to expiring is the capacity spent, then
/// unknown by raw `utilization`, then over-pace by the ratio
/// `utilization / expected` ascending (a ratio, not a difference, so accounts
/// at different points in their windows stay comparable). Excludes
/// fresh-sample-exhausted dirs the staleness-tolerant `known_exhausted` filter
/// missed. Both pickers must keep calling that one comparator — two copies is
/// how the tiers drift apart.
fn pick_target_from<'a>(
    config_dirs: &'a [String],
    has_valid_creds: impl Fn(&str) -> bool,
    is_cooled: impl Fn(&str) -> bool,
    usage: impl Fn(&str) -> Option<UsageRank>,
    known_exhausted: impl Fn(&str) -> bool,
) -> Option<String> {
    let candidates: Vec<&'a String> = config_dirs
        .iter()
        .filter(|d| has_valid_creds(d) && !is_cooled(d) && !known_exhausted(d))
        .collect();
    if candidates.is_empty() {
        return None;
    }

    // Best fresh-sample rank wins; with no fresh samples (cold start), take
    // the first surviving candidate — it passed the credential / cooldown /
    // known-exhaustion filters, which is the strongest signal available.
    candidates
        .iter()
        .filter_map(|d| usage(d).map(|rank| (*d, rank)))
        .filter(|(_, rank)| !rank.exhausted)
        .min_by(|a, b| cmp_rank(&a.1, &b.1))
        .map(|(d, _)| d.clone())
        .or_else(|| candidates.first().map(|d| (*d).clone()))
}

fn short_label(config_dir: &str) -> &str {
    Path::new(config_dir)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(config_dir)
}

// ============================================================================
// Per-request account selection (explicit account override)
// ============================================================================

/// Why a caller-supplied `account` could not be resolved to a spawnable
/// config dir. Both variants map to a 4xx at the HTTP layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountSelectError {
    /// The requested account matched no roster entry — neither an exact
    /// `config_dir` path nor a `derive_account_name` friendly name.
    NotInRoster {
        requested: String,
        roster: Vec<String>,
    },
    /// The requested account is in the roster but has no live credentials
    /// (logged out / unrefreshable) — it would 401 the moment a `claude`
    /// subprocess spawned under it.
    NotLoggedIn { config_dir: String },
}

impl AccountSelectError {
    /// A clear, caller-facing message suitable for a 4xx body.
    pub fn message(&self) -> String {
        match self {
            AccountSelectError::NotInRoster { requested, roster } => {
                format!(
                    "account '{}' not in roster; available: {}",
                    requested,
                    roster.join(", ")
                )
            }
            AccountSelectError::NotLoggedIn { config_dir } => {
                format!(
                    "account at {} has no valid credentials (logged out)",
                    config_dir
                )
            }
        }
    }
}

impl std::fmt::Display for AccountSelectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for AccountSelectError {}

/// The config dir's last path segment — the `label` the per-device account
/// feed puts on the wire.
///
/// Splits on BOTH separators rather than going through `std::path` for the
/// same reason [`derive_account_name`] does: on a Linux host a Windows-style
/// `C:\claude\.claude-hotmail` has no `file_name()` and collapses to one
/// segment, so a roster written on Windows would stop matching its own
/// published labels.
fn roster_basename(config_dir: &str) -> &str {
    config_dir.rsplit(['/', '\\']).next().unwrap_or(config_dir)
}

/// A caller-requested account resolved to a validated, spawnable config dir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAccount {
    /// The roster config dir to pin as `CLAUDE_CONFIG_DIR`.
    pub config_dir: String,
    /// The friendly account name (`derive_account_name(config_dir)`).
    pub account_name: String,
    /// `Some(secs)` when the account is currently rate-limited — the caller
    /// asked for it explicitly, so we spawn anyway but surface the risk.
    pub cooldown_remaining_secs: Option<u64>,
}

/// Resolve a caller-supplied `account` (a friendly name like `"hotmail"` OR a
/// full roster `config_dir` path) to a validated config dir. Does NOT consult
/// `account_selection_mode` — this is an explicit per-request override.
///
/// Only roster dirs (`settings::get_claude_config_dirs()`) are selectable: an
/// arbitrary path that happens to hold credentials is rejected with
/// `NotInRoster` so the API cannot point a spawn at an off-roster directory.
///
/// Errors:
/// - [`AccountSelectError::NotInRoster`] — no roster match (→ 400).
/// - [`AccountSelectError::NotLoggedIn`] — matched but no live creds (→ 409).
///
/// A cooldown never fails resolution; it is surfaced via
/// [`ResolvedAccount::cooldown_remaining_secs`] so the caller decides.
pub fn resolve_requested_account(account: &str) -> Result<ResolvedAccount, AccountSelectError> {
    resolve_from(
        account,
        &settings::get_claude_config_dirs(),
        |d| super::oauth_refresh::has_valid_credentials(d),
        |d| super::config::time_until_cooled_down(d),
    )
}

/// Pure core of [`resolve_requested_account`], parameterised over the
/// credential-validity and cooldown lookups so it can be unit-tested without
/// the settings/creds/state singletons (mirrors [`pick_from`]).
///
/// Resolution order:
/// 1. Match `account` against an exact roster entry, else a roster dir whose
///    `derive_account_name` equals `account` case-insensitively, else one whose
///    config-dir BASENAME does (`.claude-hotmail`). No match ⇒ `NotInRoster`
///    (with the available friendly names for the error body).
/// 2. `has_valid_creds(dir)` false ⇒ `NotLoggedIn`.
/// 3. Populate `cooldown_remaining_secs` from `cooldown(dir)`.
///
/// The basename arm exists because that is the `label` the per-device account
/// feed puts on the wire (`commands::ai_settings`'s `usage_twin_report`), and
/// therefore the string an operator picking an account off that feed hands
/// back. Without it, every account name the operator can actually SEE fails to
/// resolve.
fn resolve_from(
    account: &str,
    roster: &[String],
    has_valid_creds: impl Fn(&str) -> bool,
    cooldown: impl Fn(&str) -> Option<Duration>,
) -> Result<ResolvedAccount, AccountSelectError> {
    let dir = roster
        .iter()
        .find(|d| d.as_str() == account)
        .or_else(|| {
            roster
                .iter()
                .find(|d| derive_account_name(d).eq_ignore_ascii_case(account))
        })
        .or_else(|| {
            roster
                .iter()
                .find(|d| roster_basename(d).eq_ignore_ascii_case(account))
        })
        .ok_or_else(|| AccountSelectError::NotInRoster {
            requested: account.to_string(),
            roster: roster.iter().map(|d| derive_account_name(d)).collect(),
        })?;

    if !has_valid_creds(dir) {
        return Err(AccountSelectError::NotLoggedIn {
            config_dir: dir.clone(),
        });
    }

    Ok(ResolvedAccount {
        config_dir: dir.clone(),
        account_name: derive_account_name(dir),
        cooldown_remaining_secs: cooldown(dir).map(|d| d.as_secs()),
    })
}

#[cfg(test)]
mod tests {
    use super::super::config::{record_account_usage, usage_rank, PaceRank};
    use super::*;
    use std::time::Duration;

    /// Round-20 A6: the migration target pick excludes the source ACCOUNT, not
    /// the source string — another spelling of the same dir (a trailing
    /// slash, a `.` segment) is excluded too, so neither migration door ever
    /// receives a same-account pick to refuse. Other accounts stay.
    ///
    /// Mutation check: restoring the string compare (`d != exclude_dir`)
    /// keeps `.claude-a` and fails the first assertion.
    #[test]
    fn the_migration_pick_excludes_the_source_under_any_spelling() {
        let roster = || {
            vec![
                "C:/claude/.claude-a".to_string(),
                "C:/claude/.claude-b".to_string(),
            ]
        };
        assert_eq!(
            migration_candidates(roster(), "C:/claude/./.claude-a/"),
            vec!["C:/claude/.claude-b".to_string()]
        );
        assert_eq!(
            migration_candidates(roster(), "C:/claude/.claude-a"),
            vec!["C:/claude/.claude-b".to_string()]
        );
        assert_eq!(
            migration_candidates(roster(), "C:/claude/.claude-c"),
            roster(),
            "an unrelated source excludes nothing"
        );
    }

    fn ranked_under_pace(rows: &[(&str, f64, f64)]) -> Vec<UnderPace> {
        let mut v: Vec<UnderPace> = rows
            .iter()
            .map(|(d, e, s)| (d.to_string(), *e, *s))
            .collect();
        sort_by_expected_desc(&mut v);
        v
    }

    /// Drive `alternating_pick` for `n` handoffs, feeding each pick back as
    /// history, and return the account numbers (1-based, by expected rank).
    fn alternate(cands: &[UnderPace], n: usize) -> Vec<usize> {
        let mut history: Vec<String> = Vec::new();
        (0..n)
            .map(|_| {
                let pick = alternating_pick(cands, history.iter().map(String::as_str)).unwrap();
                history.push(pick.clone());
                cands.iter().position(|(d, _, _)| *d == pick).unwrap() + 1
            })
            .collect()
    }

    /// What `pick_best_account` returns IS what it published: a spawn carrying
    /// the returned value as `AccountChoice::Picked` holds exactly the account
    /// the display readers see as "the latest pick" at that instant. A pick of
    /// nothing returns nothing and leaves the global untouched.
    #[test]
    fn the_returned_pick_is_the_published_pick() {
        let _fleet = crate::mcp::fleet_policy_poller::pin_account_selection_for_test(None);
        let _restore = super::super::config::ResolvedConfigDirRestore::capture();
        let earlier = "/qontinui-test/publish-pick/earlier".to_string();
        let drawn = "/qontinui-test/publish-pick/drawn".to_string();
        super::super::config::set_resolved_config_dir(Some(earlier));

        let returned = publish_pick(Some(drawn.clone()));
        assert_eq!(returned, Some(drawn));
        assert_eq!(returned, super::super::config::get_resolved_config_dir());

        assert_eq!(publish_pick(None), None);
        assert_eq!(
            super::super::config::get_resolved_config_dir(),
            returned,
            "a pick of nothing publishes nothing"
        );
    }

    #[test]
    fn alternating_pick_follows_the_one_two_one_three_sequence() {
        let cands = ranked_under_pace(&[
            ("b", 0.6, 0.1),
            ("a", 0.8, 0.1),
            ("d", 0.2, 0.1),
            ("c", 0.4, 0.1),
        ]);
        assert_eq!(alternate(&cands, 10), vec![1, 2, 1, 3, 1, 4, 1, 2, 1, 3]);
    }

    #[test]
    fn alternating_pick_without_history_is_account_one() {
        let cands = ranked_under_pace(&[("a", 0.3, 0.1), ("b", 0.7, 0.1)]);
        assert_eq!(
            alternating_pick(&cands, std::iter::empty()),
            Some("b".into())
        );
    }

    #[test]
    fn alternating_pick_returns_to_account_one_after_any_other_target() {
        let cands = ranked_under_pace(&[("a", 0.8, 0.1), ("b", 0.6, 0.1)]);
        // The last handoff went to an account that no longer qualifies.
        assert_eq!(
            alternating_pick(&cands, ["gone"].into_iter()),
            Some("a".into())
        );
        assert_eq!(
            alternating_pick(&cands, ["a", "b"].into_iter()),
            Some("a".into())
        );
    }

    #[test]
    fn alternating_pick_continues_after_the_last_other_in_the_window() {
        let cands = ranked_under_pace(&[("a", 0.8, 0.1), ("b", 0.6, 0.1), ("c", 0.4, 0.1)]);
        assert_eq!(
            alternating_pick(&cands, ["b", "a"].into_iter()),
            Some("c".into())
        );
        assert_eq!(
            alternating_pick(&cands, ["c", "a"].into_iter()),
            Some("b".into())
        );
    }

    #[test]
    fn alternating_pick_single_account_and_empty() {
        let one = ranked_under_pace(&[("a", 0.5, 0.1)]);
        assert_eq!(alternate(&one, 3), vec![1, 1, 1]);
        assert_eq!(alternating_pick(&[], std::iter::empty()), None);
    }

    #[test]
    fn weighted_pick_maps_the_roll_onto_consecutive_ranges() {
        // Weights: a = 0.5*0.2 = 0.1, b = 0.25*0.4 = 0.1, c = 0.8*0.25 = 0.2;
        // sorted by expected: c [0, 0.2), a [0.2, 0.3), b [0.3, 0.4).
        let cands = ranked_under_pace(&[("a", 0.5, 0.2), ("b", 0.25, 0.4), ("c", 0.8, 0.25)]);
        assert_eq!(weighted_pick(&cands, 0.0), Some("c".into()));
        assert_eq!(weighted_pick(&cands, 0.49), Some("c".into()));
        assert_eq!(weighted_pick(&cands, 0.51), Some("a".into()));
        assert_eq!(weighted_pick(&cands, 0.76), Some("b".into()));
        assert_eq!(weighted_pick(&cands, 1.0), Some("b".into()));
    }

    #[test]
    fn weighted_pick_has_nothing_to_draw_from_zero_weights() {
        assert_eq!(weighted_pick(&[], 0.5), None);
        assert_eq!(
            weighted_pick(&ranked_under_pace(&[("a", 0.0, 0.3)]), 0.5),
            None
        );
    }

    #[test]
    fn spread_pool_keeps_targets_under_the_cap_in_roster_order() {
        let roster = dirs(&["a", "b", "c", "d"]);
        let load = |d: &str| match d {
            "a" => 3,
            "b" => 1,
            "c" => 0,
            _ => 5,
        };
        assert_eq!(spread_pool(&roster, |_| true, load, 3), dirs(&["b", "c"]));
    }

    #[test]
    fn spread_pool_round_robins_once_every_usable_target_is_at_the_cap() {
        let roster = dirs(&["a", "b", "c"]);
        let load = |d: &str| match d {
            "a" => 4,
            "b" => 3,
            _ => 3,
        };
        assert_eq!(spread_pool(&roster, |_| true, load, 3), dirs(&["b", "c"]));
    }

    #[test]
    fn spread_pool_ignores_unusable_targets_and_passes_through_when_none_is_usable() {
        let roster = dirs(&["a", "b", "c"]);
        // An unusable dir's low load never pulls the pool towards it.
        assert_eq!(
            spread_pool(&roster, |d| d != "c", |d| if d == "c" { 0 } else { 3 }, 3),
            dirs(&["a", "b"])
        );
        assert_eq!(spread_pool(&roster, |_| false, |_| 0, 3), roster);
        assert!(spread_pool(&[], |_| true, |_| 0, 3).is_empty());
    }

    #[test]
    fn burst_loads_counts_only_handoffs_inside_the_window() {
        let t0 = Instant::now();
        let now = t0 + BURST_WINDOW + Duration::from_secs(60);
        let ledger: VecDeque<(Instant, String)> = vec![
            (t0, "a".to_string()),
            (now - Duration::from_secs(10), "a".to_string()),
            (now - Duration::from_secs(5), "b".to_string()),
            (now, "b".to_string()),
        ]
        .into();
        let loads = burst_loads(&ledger, now);
        assert_eq!(loads.get("a"), Some(&1));
        assert_eq!(loads.get("b"), Some(&2));
    }

    /// A burst whose every pick prefers the same account (the 2026-11-12
    /// shape: one under-pace candidate, or the deterministic fallback) spreads:
    /// no target gets more than BURST_CAP picks while another usable target has
    /// fewer, and once all are full the picks round-robin.
    #[test]
    fn a_burst_that_always_prefers_one_account_is_spread_across_the_roster() {
        let roster = dirs(&["ben", "lukas", "paktis", "iris"]);
        let now = Instant::now();
        let mut ledger: VecDeque<(Instant, String)> = VecDeque::new();
        let mut picks = Vec::new();
        for _ in 0..20 {
            let loads = burst_loads(&ledger, now);
            let pool = spread_pool(
                &roster,
                |_| true,
                |d| loads.get(d).copied().unwrap_or(0),
                BURST_CAP,
            );
            // The strategy's preference: "ben" whenever it is offered, else
            // the first account in the pool.
            let pick = pool
                .iter()
                .find(|d| *d == "ben")
                .or_else(|| pool.first())
                .cloned()
                .expect("a usable roster always yields a pick");
            ledger.push_back((now, pick.clone()));
            picks.push(pick);
        }
        let count = |d: &str| picks.iter().filter(|p| *p == d).count();
        // The first 3 * 4 picks fill every target to the cap, ben first,
        // then each other target in roster order.
        let mut fill = Vec::new();
        for d in ["ben", "lukas", "paktis", "iris"] {
            fill.extend(std::iter::repeat(d.to_string()).take(BURST_CAP));
        }
        assert_eq!(&picks[..12], &fill[..]);
        for d in ["ben", "lukas", "paktis", "iris"] {
            assert_eq!(count(d), 5, "{d} got {}", count(d));
        }
    }

    #[test]
    fn prune_handoffs_drops_entries_older_than_the_window() {
        let t0 = Instant::now();
        let mut ledger: VecDeque<(Instant, String)> = [
            (t0, "old".to_string()),
            (t0 + Duration::from_secs(10), "edge".to_string()),
            (t0 + Duration::from_secs(20), "new".to_string()),
        ]
        .into();
        prune_handoffs(&mut ledger, t0 + HANDOFF_WINDOW + Duration::from_secs(5));
        assert_eq!(
            ledger.iter().map(|(_, d)| d.as_str()).collect::<Vec<_>>(),
            vec!["edge", "new"]
        );
    }

    #[test]
    fn alternating_pick_neither_repeats_nor_skips_when_ranks_move() {
        // b and c were served; c's rank has since risen above b's, and d was
        // never served. The next "other" is d, not b again.
        let cands = ranked_under_pace(&[
            ("a", 0.9, 0.1),
            ("c", 0.7, 0.1),
            ("b", 0.6, 0.1),
            ("d", 0.5, 0.1),
        ]);
        assert_eq!(
            alternating_pick(&cands, ["a", "b", "a", "c", "a"].into_iter()),
            Some("d".into())
        );
        // All served: the one served longest ago.
        assert_eq!(
            alternating_pick(&cands, ["a", "b", "a", "c", "a", "d", "a"].into_iter()),
            Some("b".into())
        );
    }

    #[test]
    fn choose_handoff_target_dispatches_on_mode() {
        let cands = ranked_under_pace(&[("a", 0.8, 0.1), ("b", 0.6, 0.3)]);
        let none: [&str; 0] = [];
        assert_eq!(
            choose_handoff_target(
                AccountSelectionMode::AlternatingHandoff,
                &cands,
                none.into_iter(),
                0.0
            ),
            Some("a".into())
        );
        // Weights: a 0.08, b 0.18; a roll of 0.5 lands in b's range.
        assert_eq!(
            choose_handoff_target(
                AccountSelectionMode::WeightedRandom,
                &cands,
                none.into_iter(),
                0.5
            ),
            Some("b".into())
        );
        for mode in [
            AccountSelectionMode::Manual,
            AccountSelectionMode::LeastUsage,
            AccountSelectionMode::HighestExpectedUsage,
        ] {
            assert_eq!(
                choose_handoff_target(mode, &cands, none.into_iter(), 0.5),
                None
            );
        }
        // Nothing under pace: no strategy pick, the caller falls back.
        assert_eq!(
            choose_handoff_target(
                AccountSelectionMode::AlternatingHandoff,
                &[],
                none.into_iter(),
                0.0
            ),
            None
        );
    }

    #[test]
    fn alternating_pick_without_the_exhausted_source_starts_from_the_next_account() {
        // Account 1 ("a") ran out and is the source, so it is not a candidate:
        // the sequence runs over the remaining accounts, b first.
        let cands = ranked_under_pace(&[("b", 0.6, 0.1), ("c", 0.4, 0.1)]);
        assert_eq!(
            alternating_pick(&cands, ["a", "b", "a"].into_iter()),
            Some("b".into())
        );
        assert_eq!(
            alternating_pick(&cands, ["a", "b"].into_iter()),
            Some("c".into())
        );
    }

    // The pick logic in `pick_best_account` reads global settings
    // (`settings::get_ai_settings`, `settings::get_claude_config_dirs`),
    // which are not test-mode-injectable in this codebase. The selection
    // *math* — "first non-cooled, else closest-to-expiry" — is exercised
    // directly against `super::config` helpers below so we still get
    // regression coverage on the algorithm without a settings shim.
    //
    // These tests share the `ACCOUNT_COOLDOWNS` static with the config
    // tests, so use unique dir paths and clear only the entries this test
    // touches via `clear_test_dir`.

    fn clear_test_dir(dir: &str) {
        // Switch-to-account clears the cooldown entry for the target dir
        // without touching anything else. But it requires the dir to be in
        // the configured list, which it isn't in tests — so we go through
        // the map directly via a brand-new helper. The simplest reliable
        // path is to mark with zero duration: `time_until_cooled_down`
        // saturates to None and `is_account_cooled_down` reports false
        // (since elapsed >= ZERO immediately). Subsequent assertions in
        // *other* tests use different dir names, so they aren't affected.
        super::super::config::mark_account_rate_limited_with_duration(dir, Duration::ZERO);
    }

    #[test]
    fn closest_to_expiry_wins_when_all_cooled() {
        // Unique paths per test to avoid cross-test pollution of the
        // shared `ACCOUNT_COOLDOWNS` static.
        let dir_long = "/test/account_usage/closest_long";
        let dir_short = "/test/account_usage/closest_short";
        clear_test_dir(dir_long);
        clear_test_dir(dir_short);

        super::super::config::mark_account_rate_limited_with_duration(
            dir_long,
            Duration::from_secs(600),
        );
        super::super::config::mark_account_rate_limited_with_duration(
            dir_short,
            Duration::from_secs(30),
        );

        // Mirrors the "all cooled → min remaining" branch of `pick_best_account`.
        let chosen = [dir_long, dir_short]
            .into_iter()
            .min_by_key(|d| {
                super::super::config::time_until_cooled_down(d).unwrap_or(Duration::ZERO)
            })
            .unwrap();

        assert_eq!(
            chosen, dir_short,
            "should pick the account with the shortest remaining cooldown"
        );

        clear_test_dir(dir_long);
        clear_test_dir(dir_short);
    }

    #[test]
    fn first_uncooled_wins_when_any_available() {
        let dir_cooled = "/test/account_usage/first_cooled";
        let dir_available = "/test/account_usage/first_available";
        clear_test_dir(dir_cooled);
        clear_test_dir(dir_available);

        super::super::config::mark_account_rate_limited_with_duration(
            dir_cooled,
            Duration::from_secs(600),
        );
        // Leave dir_available unmarked → it should be selected first.

        // Mirrors the "first non-cooled" branch of `pick_best_account`.
        let chosen = [dir_cooled, dir_available]
            .into_iter()
            .find(|d| !super::super::config::is_account_cooled_down(d));

        assert_eq!(chosen, Some(dir_available));

        clear_test_dir(dir_cooled);
    }

    #[test]
    fn short_label_returns_basename() {
        assert_eq!(short_label("/home/josh/.claude-hotmail"), ".claude-hotmail");
        assert_eq!(short_label("relative/path/.claude"), ".claude");
        // No separators → returns the whole string.
        assert_eq!(short_label("name-only"), "name-only");
    }

    // --- pick_from: the pure selection core ---------------------------------
    //
    // `pick_from` is parameterised over the cooldown/usage/expiry lookups, so
    // these tests inject closures and assert the ranking directly — no global
    // settings/state needed. `usage` returns a `UsageRank`: a usable account
    // beats an exhausted one regardless of pace, then under-pace beats unknown
    // beats over-pace, then that tier's own key in that tier's own direction
    // (highest `expected` under pace, lowest `utilization` when unknown,
    // lowest `utilization / expected` ratio over pace) — mirroring the
    // frontend `compareByUsageHeadroom` plus the out-of-tokens guard.

    fn dirs(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    /// A usable account measured UNDER its projected pace, whose 7-day window
    /// is `expected` of the way through. Higher wins (use-it-or-lose-it).
    fn under(expected: f64) -> UsageRank {
        UsageRank {
            exhausted: false,
            pace: PaceRank::UnderPace { expected },
        }
    }

    /// A usable account measured AT OR OVER its pace, at `ratio =
    /// utilization / expected`. Lower wins.
    fn over(ratio: f64) -> UsageRank {
        UsageRank {
            exhausted: false,
            pace: PaceRank::OverPace { ratio },
        }
    }

    /// A usable account with no usable pace signal, ranked on raw
    /// `utilization`. Lower wins.
    fn unknown(utilization: f64) -> UsageRank {
        UsageRank {
            exhausted: false,
            pace: PaceRank::Unknown { utilization },
        }
    }

    /// Same pace key as `rank`, but flagged exhausted — the dominating tier.
    fn exhausted(rank: UsageRank) -> UsageRank {
        UsageRank {
            exhausted: true,
            pace: rank.pace,
        }
    }

    // Every legacy test injects `|_| true` for the credential-validity filter
    // (all candidates authenticated) so its assertion isolates the ranking it
    // targets. The credential-filter behaviour itself is exercised by the
    // `credential_*` tests at the end of this module.

    #[test]
    fn highest_expected_wins_among_under_pace() {
        let d = dirs(&["/a", "/b", "/c"]);
        // All three are under their projected pace. /b's 7-day window is
        // furthest along (highest `expected`), so its unused capacity expires
        // soonest → chosen, even though /a sorts first by position.
        let chosen = pick_from(
            &d,
            |_| true,  // all valid
            |_| false, // none cooled
            |x| match x {
                "/a" => Some(under(0.30)),
                "/b" => Some(under(0.85)),
                "/c" => Some(under(0.50)),
                _ => None,
            },
            |_| false,
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/b"));
    }

    #[test]
    fn under_pace_beats_unknown_beats_over_pace() {
        let d = dirs(&["/over", "/unknown", "/under"]);
        // The pace TIER dominates each tier's own key: /over has the least
        // possible overrun and /unknown is barely used, but only /under has
        // measured spare capacity that expires at its reset.
        let chosen = pick_from(
            &d,
            |_| true,
            |_| false,
            |x| match x {
                "/over" => Some(over(1.0001)),
                "/unknown" => Some(unknown(0.01)),
                // Lowest possible `expected` inside the winning tier.
                "/under" => Some(under(0.02)),
                _ => None,
            },
            |_| false,
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/under"));

        // Drop the under-pace account: unknown still beats over-pace.
        let d2 = dirs(&["/over", "/unknown"]);
        let chosen2 = pick_from(
            &d2,
            |_| true,
            |_| false,
            |x| match x {
                "/over" => Some(over(1.0001)),
                "/unknown" => Some(unknown(0.99)),
                _ => None,
            },
            |_| false,
            |_| None,
        );
        assert_eq!(
            chosen2.as_deref(),
            Some("/unknown"),
            "an unmeasured account is not KNOWN over budget, so it outranks one that is"
        );
    }

    #[test]
    fn usable_account_beats_exhausted_with_better_pace_key() {
        let d = dirs(&["/full", "/usable"]);
        // /full is under pace with the best possible pace key (its window is
        // 95% elapsed) BUT it is exhausted. /usable is measured over pace
        // (a worse tier) yet has tokens left → must win.
        let chosen = pick_from(
            &d,
            |_| true,
            |_| false,
            |x| match x {
                "/full" => Some(exhausted(under(0.95))), // exhausted, best pace key
                "/usable" => Some(over(1.20)),           // usable, worst pace tier
                _ => None,
            },
            |_| false,
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/usable"));
    }

    #[test]
    fn all_exhausted_picks_best_pace_key_among_them() {
        let d = dirs(&["/a", "/b"]);
        // Both exhausted → the pace key still decides between them, so /b
        // (window furthest along) is the least-bad fallback choice.
        let chosen = pick_from(
            &d,
            |_| true,
            |_| false,
            |x| match x {
                "/a" => Some(exhausted(under(0.20))),
                "/b" => Some(exhausted(under(0.90))),
                _ => None,
            },
            |_| false,
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/b"));
    }

    #[test]
    fn cooled_account_excluded_even_with_best_pace_key() {
        let d = dirs(&["/a", "/b"]);
        // /a has the best pace key but is cooled → must not be picked.
        let chosen = pick_from(
            &d,
            |_| true,
            |x| x == "/a",
            |x| match x {
                "/a" => Some(under(0.99)),
                "/b" => Some(over(1.50)),
                _ => None,
            },
            |_| false,
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/b"));
    }

    // --- end-to-end rosters: real `record_account_usage` → `usage_rank` ------
    //
    // The tests above inject a hand-built `UsageRank` to pin the comparator.
    // These three go through the REAL classifier instead — they record probe
    // fields into the selection snapshot and let `usage_rank` build the key —
    // so they cover the tier boundaries and the ratio guard as well as the
    // ordering. `USAGE_SNAPSHOT` is a process-global keyed by config dir, so
    // every roster below uses dir paths unique to its own test.

    /// REGRESSION — the measured roster the rule was written against.
    ///
    /// Source: `GET http://127.0.0.1:9876/analytics/account-usage` on
    /// merytshost, 2026-09-01, `source == "oauth_usage"`. Re-measure there if
    /// these numbers ever need refreshing.
    ///
    /// | account | actual | expected | delta |
    /// |---|---|---|---|
    /// | `.claude-paktis` | 0.79 | 0.8037 | −0.0137 |
    /// | `.claude-iris` | 0.56 | 0.6489 | −0.0889 |
    /// | `.claude-qontinui` | 0.50 | 0.5894 | −0.0894 |
    /// | `.claude-hotmail` | 0.29 | 0.3810 | −0.0910 |
    /// | `.claude-pakqon` | 0.04 | 0.0596 | −0.0196 |
    /// | `.claude` (gmail) | 1.00 | 0.8275 | +0.1725 (EXHAUSTED) |
    /// | `.claude-paktis-gmail` | 0.76 | 0.7025 | +0.0575 |
    /// | `.claude-tiohorst` | 0.79 | 0.4822 | +0.3078 |
    #[test]
    fn measured_roster_2026_09_01_picks_paktis_not_hotmail() {
        let base = "/test/account_usage/roster_2026_09_01";
        let paktis = format!("{base}/.claude-paktis");
        let iris = format!("{base}/.claude-iris");
        let qontinui = format!("{base}/.claude-qontinui");
        let hotmail = format!("{base}/.claude-hotmail");
        let pakqon = format!("{base}/.claude-pakqon");
        let gmail = format!("{base}/.claude");
        let paktis_gmail = format!("{base}/.claude-paktis-gmail");
        let tiohorst = format!("{base}/.claude-tiohorst");

        record_account_usage(&[
            (paktis.clone(), 0.79, Some(-0.0137), Some(0.8037), false),
            (iris.clone(), 0.56, Some(-0.0889), Some(0.6489), false),
            (qontinui.clone(), 0.50, Some(-0.0894), Some(0.5894), false),
            (hotmail.clone(), 0.29, Some(-0.0910), Some(0.3810), false),
            (pakqon.clone(), 0.04, Some(-0.0196), Some(0.0596), false),
            (gmail.clone(), 1.00, Some(0.1725), Some(0.8275), true),
            (
                paktis_gmail.clone(),
                0.76,
                Some(0.0575),
                Some(0.7025),
                false,
            ),
            (tiohorst.clone(), 0.79, Some(0.3078), Some(0.4822), false),
        ]);

        let d = vec![
            paktis.clone(),
            iris,
            qontinui,
            hotmail.clone(),
            pakqon,
            gmail,
            paktis_gmail,
            tiohorst,
        ];
        let chosen = pick_from(&d, |_| true, |_| false, usage_rank, |_| false, |_| None);

        assert_eq!(
            chosen.as_deref(),
            Some(paktis.as_str()),
            "among the under-pace accounts, paktis' window is furthest along (expected 0.8037), \
             so its spare capacity is the capacity that expires soonest"
        );
        assert_ne!(
            chosen.as_deref(),
            Some(hotmail.as_str()),
            "hotmail is what the DISPLACED min-usage_delta key picked — it is the account with \
             the MOST runway, i.e. the capacity in no danger of expiring"
        );
    }

    /// The constructed pair the measured roster cannot distinguish.
    ///
    /// Both accounts are over pace, and the two candidate rules disagree:
    ///   X = 0.14 used / 0.10 expected → delta **+0.04**, ratio **1.400**
    ///   Y = 0.85 used / 0.80 expected → delta **+0.05**, ratio **1.063**
    ///
    /// Difference-ascending (the displaced key) picks X. The ratio rule picks
    /// Y. **An assertion of X here means the code reverted to the displaced
    /// difference key.**
    #[test]
    fn over_pace_ranks_by_ratio_not_by_difference() {
        let base = "/test/account_usage/ratio_vs_difference";
        let x = format!("{base}/x-early-window");
        let y = format!("{base}/y-late-window");

        record_account_usage(&[
            (x.clone(), 0.14, Some(0.04), Some(0.10), false),
            (y.clone(), 0.85, Some(0.05), Some(0.80), false),
        ]);

        let d = vec![x.clone(), y.clone()];
        let chosen = pick_from(&d, |_| true, |_| false, usage_rank, |_| false, |_| None);

        assert_eq!(
            chosen.as_deref(),
            Some(y.as_str()),
            "Y is 6% past its own pace with the week nearly done; X is 40% past its pace with a \
             nearly-full week to go. Picking X would mean the ranking reverted to usage_delta."
        );
    }

    /// The operator's fallback sentence, literally: "if no accounts have less
    /// than expected token usage, fall back to the ratio calculation."
    /// A roster where EVERY candidate is at or over pace must still return a
    /// pick — `pick_from` never returns `None` with valid, uncooled accounts.
    #[test]
    fn all_over_pace_roster_still_picks_by_ratio() {
        let base = "/test/account_usage/all_over_pace";
        let a = format!("{base}/a"); // 0.60 / 0.50 → ratio 1.200
        let b = format!("{base}/b"); // 0.90 / 0.85 → ratio 1.059  ← least over
        let c = format!("{base}/c"); // 0.30 / 0.10 → ratio 3.000

        record_account_usage(&[
            (a.clone(), 0.60, Some(0.10), Some(0.50), false),
            (b.clone(), 0.90, Some(0.05), Some(0.85), false),
            (c.clone(), 0.30, Some(0.20), Some(0.10), false),
        ]);

        let d = vec![a, b.clone(), c];
        let chosen = pick_from(&d, |_| true, |_| false, usage_rank, |_| false, |_| None);

        assert!(
            chosen.is_some(),
            "spawn-time selection must always pin something"
        );
        assert_eq!(
            chosen.as_deref(),
            Some(b.as_str()),
            "least-over RELATIVE to its own pace wins the fallback tier"
        );
    }

    #[test]
    fn falls_back_to_first_available_when_no_usage_data() {
        let d = dirs(&["/a", "/b", "/c"]);
        // No fresh samples → legacy "first non-cooled" behaviour. /a is cooled,
        // so /b (first available) wins.
        let chosen = pick_from(&d, |_| true, |x| x == "/a", |_| None, |_| false, |_| None);
        assert_eq!(chosen.as_deref(), Some("/b"));
    }

    #[test]
    fn stale_fallback_skips_known_exhausted() {
        let d = dirs(&["/gmail", "/hotmail", "/paktis"]);
        // Stale snapshot: no fresh ranks. /gmail is known-exhausted and NOT
        // cooled (the usage probe's 429 doesn't set an inference cooldown), so
        // the cold-start fallback must skip it and take the first non-exhausted
        // available account.
        let chosen = pick_from(
            &d,
            |_| true,
            |_| false,         // none cooled
            |_| None,          // no fresh usage sample (stale)
            |x| x == "/gmail", // gmail last seen exhausted
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/hotmail"));
    }

    #[test]
    fn stale_fallback_all_known_exhausted_returns_first() {
        let d = dirs(&["/a", "/b"]);
        // Stale snapshot and every available account known-exhausted → still
        // return something (first available) rather than nothing.
        let chosen = pick_from(&d, |_| true, |_| false, |_| None, |_| true, |_| None);
        assert_eq!(chosen.as_deref(), Some("/a"));
    }

    #[test]
    fn ranks_only_accounts_with_samples_then_keeps_them() {
        let d = dirs(&["/a", "/b"]);
        // Only /b has a sample → it is selected (a known-rank account is
        // preferred over an unprobed one).
        let chosen = pick_from(
            &d,
            |_| true,
            |_| false,
            |x| if x == "/b" { Some(under(0.40)) } else { None },
            |_| false,
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/b"));
    }

    #[test]
    fn single_account_is_pinned() {
        // One configured account, no usage sample, not cooled → it is selected
        // (the single-account case must resolve, not no-op).
        let d = dirs(&["/only"]);
        let chosen = pick_from(&d, |_| true, |_| false, |_| None, |_| false, |_| None);
        assert_eq!(chosen.as_deref(), Some("/only"));
    }

    #[test]
    fn single_exhausted_account_still_pinned() {
        // One account, exhausted → still the only option, so still selected.
        let d = dirs(&["/only"]);
        let chosen = pick_from(
            &d,
            |_| true,
            |_| false,
            |_| Some(exhausted(over(1.0))),
            |_| true,
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/only"));
    }

    #[test]
    fn all_cooled_picks_soonest_to_expire() {
        let d = dirs(&["/a", "/b"]);
        let chosen = pick_from(
            &d,
            |_| true,
            |_| true, // all cooled
            |_| None,
            |_| false,
            |x| match x {
                "/a" => Some(Duration::from_secs(600)),
                "/b" => Some(Duration::from_secs(30)),
                _ => None,
            },
        );
        assert_eq!(chosen.as_deref(), Some("/b"));
    }

    #[test]
    fn empty_config_dirs_returns_none() {
        let d: Vec<String> = Vec::new();
        let chosen = pick_from(&d, |_| true, |_| false, |_| None, |_| false, |_| None);
        assert_eq!(chosen, None);
    }

    // --- pick_from_highest_expected: the HighestExpectedUsage ranking core --
    //
    // `usage` returns `Some(expected_utilization)` only for accounts under
    // their expected pace (mirrors `usage_rank_highest_expected`); `None`
    // (over-pace, exhausted, or no sample) falls through to the same
    // cold-start / cooldown fallback `pick_from` uses.

    #[test]
    fn highest_expected_wins_among_under_pace_accounts() {
        let d = dirs(&["/a", "/b", "/c"]);
        // All under pace; /b has the highest expected utilization → chosen.
        let chosen = pick_from_highest_expected(
            &d,
            |_| true,
            |_| false,
            |x| match x {
                "/a" => Some(0.40),
                "/b" => Some(0.90),
                "/c" => Some(0.55),
                _ => None,
            },
            |_| false,
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/b"));
    }

    #[test]
    fn over_pace_account_excluded_even_with_highest_expected() {
        let d = dirs(&["/over", "/under"]);
        // /over has a higher expected_utilization but is at/over pace (usage()
        // returns None for it, mirroring usage_rank_highest_expected) → must
        // not be picked; /under wins despite lower expected usage.
        let chosen = pick_from_highest_expected(
            &d,
            |_| true,
            |_| false,
            |x| match x {
                "/over" => None,
                "/under" => Some(0.30),
                _ => None,
            },
            |_| false,
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/under"));
    }

    #[test]
    fn all_over_pace_falls_back_to_first_not_known_exhausted() {
        let d = dirs(&["/a", "/b"]);
        // Neither account is under pace (usage() → None for both) → falls
        // back like a stale snapshot: first available not known-exhausted.
        let chosen =
            pick_from_highest_expected(&d, |_| true, |_| false, |_| None, |x| x == "/a", |_| None);
        assert_eq!(chosen.as_deref(), Some("/b"));
    }

    #[test]
    fn highest_expected_cooled_account_excluded() {
        let d = dirs(&["/a", "/b"]);
        // /a has the higher expected usage but is cooled → must not be picked.
        let chosen = pick_from_highest_expected(
            &d,
            |_| true,
            |x| x == "/a",
            |x| match x {
                "/a" => Some(0.95),
                "/b" => Some(0.30),
                _ => None,
            },
            |_| false,
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/b"));
    }

    #[test]
    fn highest_expected_all_cooled_picks_soonest_to_expire() {
        let d = dirs(&["/a", "/b"]);
        let chosen = pick_from_highest_expected(
            &d,
            |_| true,
            |_| true, // all cooled
            |_| None,
            |_| false,
            |x| match x {
                "/a" => Some(Duration::from_secs(600)),
                "/b" => Some(Duration::from_secs(30)),
                _ => None,
            },
        );
        assert_eq!(chosen.as_deref(), Some("/b"));
    }

    #[test]
    fn highest_expected_single_account_is_pinned() {
        let d = dirs(&["/only"]);
        let chosen =
            pick_from_highest_expected(&d, |_| true, |_| false, |_| None, |_| false, |_| None);
        assert_eq!(chosen.as_deref(), Some("/only"));
    }

    #[test]
    fn highest_expected_credential_invalid_dir_never_selected() {
        let d = dirs(&["/no-creds", "/authed"]);
        // /no-creds has the highest expected usage but no live credentials →
        // excluded entirely; /authed wins despite lower expected usage.
        let chosen = pick_from_highest_expected(
            &d,
            |x| x == "/authed",
            |_| false,
            |x| match x {
                "/no-creds" => Some(0.95),
                "/authed" => Some(0.30),
                _ => None,
            },
            |_| false,
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/authed"));
    }

    // --- credential-validity filter (highest precedence) --------------------

    #[test]
    fn credential_invalid_dir_never_selected() {
        let d = dirs(&["/no-creds", "/authed"]);
        // /no-creds has the best pace key but no live credentials → must be
        // excluded entirely; /authed wins despite a worse one.
        let chosen = pick_from(
            &d,
            |x| x == "/authed",
            |_| false,
            |x| match x {
                "/no-creds" => Some(under(0.99)),
                "/authed" => Some(over(1.30)),
                _ => None,
            },
            |_| false,
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/authed"));
    }

    #[test]
    fn expired_refreshable_account_is_selectable() {
        let d = dirs(&["/refreshable"]);
        // `has_valid_credentials` returns true for an expired-but-refreshed dir;
        // model that with the injected validity closure → it stays selectable.
        let chosen = pick_from(
            &d,
            |x| x == "/refreshable",
            |_| false,
            |_| None,
            |_| false,
            |_| None,
        );
        assert_eq!(chosen.as_deref(), Some("/refreshable"));
    }

    /// G1 REGRESSION, end-to-end through the REAL credential filter
    /// (`oauth_refresh::has_valid_credentials`, which IS what
    /// [`pick_best_account`] injects).
    ///
    /// An account whose refresh grant the token endpoint has REVOKED still
    /// holds a non-empty `refreshToken` string on disk forever. If the
    /// credential predicate answers off that string's presence, `LeastUsage`
    /// selection will pin the DEAD account over a healthy one whenever it ranks
    /// better on the pace key — every spawn under it then 401-zombies. The
    /// revoked account must be filtered out before ranking ever happens.
    #[test]
    fn revoked_account_is_never_selected_over_a_healthy_one() {
        fn write_creds(dir: &std::path::Path, refresh_token: &str, expires_at_ms: i64) {
            let body = serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "sk-oauth-test",
                    "refreshToken": refresh_token,
                    "expiresAt": expires_at_ms,
                    "scopes": ["user:inference"],
                }
            });
            std::fs::write(dir.join(".credentials.json"), body.to_string()).expect("write creds");
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;

        let revoked_dir = tempfile::tempdir().expect("tempdir");
        let healthy_dir = tempfile::tempdir().expect("tempdir");
        // Expired access token + a refresh token the server has revoked.
        write_creds(revoked_dir.path(), "rt-revoked", now_ms - 60_000);
        // Comfortably live.
        write_creds(healthy_dir.path(), "rt-live", now_ms + 3_600_000);

        let revoked = revoked_dir.path().to_string_lossy().to_string();
        let healthy = healthy_dir.path().to_string_lossy().to_string();
        super::super::oauth_refresh::mark_grant_revoked_for_test(&revoked);

        let d = dirs(&[revoked.as_str(), healthy.as_str()]);
        let chosen = pick_from(
            &d,
            // The REAL filter — not a stub.
            |x| super::super::oauth_refresh::has_valid_credentials(x),
            |_| false,
            // The revoked account ranks BEST on the pace key (its window is
            // 99% elapsed, so its spare capacity expires soonest), so it wins the
            // LeastUsage comparison the moment it survives the validity filter.
            |x| {
                if x == revoked {
                    Some(under(0.99))
                } else {
                    Some(over(1.30))
                }
            },
            |_| false,
            |_| None,
        );
        assert_eq!(
            chosen.as_deref(),
            Some(healthy.as_str()),
            "a revoked account must be filtered out before ranking — otherwise LeastUsage pins \
             the dead account over the healthy one"
        );
    }

    #[test]
    fn no_valid_account_returns_none() {
        let d = dirs(&["/a", "/b"]);
        // Every candidate lacks live credentials → no spawnable account. `None`
        // is the signal the spawn path uses to fail loud instead of 401-zombie.
        let chosen = pick_from(&d, |_| false, |_| false, |_| None, |_| false, |_| None);
        assert_eq!(chosen, None);
    }

    #[test]
    fn all_valid_cooled_never_picks_credentialless_dir() {
        let d = dirs(&["/no-creds", "/authed-cooled"]);
        // Every credential-valid account is cooled; a credential-LESS dir has no
        // cooldown (remaining → None → ZERO) and would win the min if the
        // all-cooled fallback didn't restrict to valid dirs. It must not.
        let chosen = pick_from(
            &d,
            |x| x == "/authed-cooled",
            |x| x == "/authed-cooled", // the only valid account is cooled
            |_| None,
            |_| false,
            |x| {
                if x == "/authed-cooled" {
                    Some(Duration::from_secs(300))
                } else {
                    None
                }
            },
        );
        assert_eq!(chosen.as_deref(), Some("/authed-cooled"));
    }

    // --- pick_target_from: migration-target selection ------------------------
    //
    // Migration differs from spawn-time selection in one key way: it may
    // return `None`. Moving a session onto another dead account is pure
    // churn, so exhausted/cooled/credential-less dirs are filtered out
    // entirely instead of falling back to "least bad".

    #[test]
    fn migration_target_highest_expected_under_pace_wins() {
        let d = dirs(&["/gmail", "/paktis"]);
        let chosen = pick_target_from(
            &d,
            |_| true,
            |_| false,
            |x| match x {
                "/gmail" => Some(under(0.30)),
                "/paktis" => Some(under(0.85)), // window furthest along
                _ => None,
            },
            |_| false,
        );
        assert_eq!(chosen.as_deref(), Some("/paktis"));
    }

    #[test]
    fn migration_target_none_when_all_exhausted() {
        let d = dirs(&["/gmail", "/paktis"]);
        let chosen = pick_target_from(
            &d,
            |_| true,
            |_| false,
            |_| Some(exhausted(over(1.0))),
            |_| true, // every candidate known-exhausted
        );
        assert_eq!(
            chosen, None,
            "migrating onto another exhausted account gains nothing"
        );
    }

    #[test]
    fn migration_target_none_when_all_cooled_or_credentialless() {
        let d = dirs(&["/no-creds", "/cooled"]);
        let chosen = pick_target_from(
            &d,
            |x| x == "/cooled", // only /cooled is authenticated…
            |x| x == "/cooled", // …but it's in cooldown
            |_| None,
            |_| false,
        );
        assert_eq!(chosen, None);
    }

    #[test]
    fn migration_target_fresh_exhausted_sample_filtered() {
        // `known_exhausted` (long TTL) says fine, but the FRESH sample says
        // exhausted — the fresh signal must win and the dir be skipped.
        let d = dirs(&["/stale-ok-fresh-dead", "/usable"]);
        let chosen = pick_target_from(
            &d,
            |_| true,
            |_| false,
            |x| match x {
                "/stale-ok-fresh-dead" => Some(exhausted(under(0.95))),
                "/usable" => Some(over(1.20)),
                _ => None,
            },
            |_| false,
        );
        assert_eq!(chosen.as_deref(), Some("/usable"));
    }

    #[test]
    fn migration_target_cold_start_takes_first_surviving() {
        // No fresh usage samples at all: the filters are the only signal —
        // first survivor wins rather than returning None.
        let d = dirs(&["/cooled", "/a", "/b"]);
        let chosen = pick_target_from(&d, |_| true, |x| x == "/cooled", |_| None, |_| false);
        assert_eq!(chosen.as_deref(), Some("/a"));
    }

    // --- resolve_from: per-request account selection ------------------------
    //
    // `resolve_from` is parameterised over the credential-validity + cooldown
    // lookups, so these tests inject closures and fixture roster dirs — no
    // global settings/creds/state needed. Windows-style fixture dirs exercise
    // the cross-platform `derive_account_name` split.

    fn win_roster() -> Vec<String> {
        dirs(&[
            "C:\\claude\\.claude-hotmail",
            "C:\\claude\\.claude-gmail",
            "C:\\claude\\.claude-paktis",
        ])
    }

    #[test]
    fn resolve_in_roster_by_friendly_name() {
        let roster = win_roster();
        let resolved = resolve_from("gmail", &roster, |_| true, |_| None)
            .expect("friendly name should resolve");
        assert_eq!(resolved.config_dir, "C:\\claude\\.claude-gmail");
        assert_eq!(resolved.account_name, "gmail");
        assert_eq!(resolved.cooldown_remaining_secs, None);
    }

    #[test]
    fn resolve_in_roster_by_friendly_name_case_insensitive() {
        let roster = win_roster();
        let resolved = resolve_from("HotMail", &roster, |_| true, |_| None)
            .expect("case-insensitive friendly name should resolve");
        assert_eq!(resolved.config_dir, "C:\\claude\\.claude-hotmail");
        assert_eq!(resolved.account_name, "hotmail");
    }

    #[test]
    fn resolve_in_roster_by_exact_path() {
        let roster = win_roster();
        let resolved = resolve_from("C:\\claude\\.claude-paktis", &roster, |_| true, |_| None)
            .expect("exact path should resolve");
        assert_eq!(resolved.config_dir, "C:\\claude\\.claude-paktis");
        assert_eq!(resolved.account_name, "paktis");
    }

    /// The per-device account feed publishes the config-dir BASENAME as
    /// `label`, so that string has to resolve — otherwise every account name
    /// an operator can see is unusable as a spawn pin.
    #[test]
    fn resolve_in_roster_by_published_label() {
        let roster = win_roster();
        let resolved = resolve_from(".claude-gmail", &roster, |_| true, |_| None)
            .expect("the published wire label should resolve");
        assert_eq!(resolved.config_dir, "C:\\claude\\.claude-gmail");
        assert_eq!(resolved.account_name, "gmail");
    }

    #[test]
    fn resolve_off_roster_name_errors_with_roster_list() {
        let roster = win_roster();
        let err = resolve_from("nonexistent", &roster, |_| true, |_| None)
            .expect_err("off-roster name must error");
        match err {
            AccountSelectError::NotInRoster { requested, roster } => {
                assert_eq!(requested, "nonexistent");
                assert_eq!(roster, vec!["hotmail", "gmail", "paktis"]);
            }
            other => panic!("expected NotInRoster, got {:?}", other),
        }
    }

    #[test]
    fn resolve_logged_out_account_errors() {
        let roster = win_roster();
        // Matched by name but has_valid_creds returns false → NotLoggedIn.
        let err = resolve_from("gmail", &roster, |_| false, |_| None)
            .expect_err("logged-out account must error");
        match err {
            AccountSelectError::NotLoggedIn { config_dir } => {
                assert_eq!(config_dir, "C:\\claude\\.claude-gmail");
            }
            other => panic!("expected NotLoggedIn, got {:?}", other),
        }
    }

    #[test]
    fn resolve_cooled_down_account_populates_remaining_secs() {
        let roster = win_roster();
        let resolved = resolve_from(
            "hotmail",
            &roster,
            |_| true,
            |d| {
                if d == "C:\\claude\\.claude-hotmail" {
                    Some(Duration::from_secs(90))
                } else {
                    None
                }
            },
        )
        .expect("cooled-down account still resolves (warn, not fail)");
        assert_eq!(resolved.account_name, "hotmail");
        assert_eq!(resolved.cooldown_remaining_secs, Some(90));
    }

    #[test]
    fn resolve_error_message_lists_available_names() {
        let roster = win_roster();
        let err = resolve_from("bogus", &roster, |_| true, |_| None).unwrap_err();
        let msg = err.message();
        assert!(msg.contains("bogus"), "message names the request: {}", msg);
        assert!(
            msg.contains("hotmail") && msg.contains("gmail") && msg.contains("paktis"),
            "message lists available accounts: {}",
            msg
        );
    }
}
