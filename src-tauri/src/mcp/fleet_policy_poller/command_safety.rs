//! Process-global cache #8: the tenant-wide **command-safety rewrite** dial
//! (`command_safety_rewrite`, plan
//! `2026-10-03-runner-sessions-stop-on-builtin-command-safety-prompts`, D5/D6).
//!
//! Whether the runner's `--settings` carrier registers the `PreToolUse` `Bash`
//! guard ([`crate::session::claude_hook::BashGuard`]), which turns a command
//! Claude Code's own command-safety check would stop on into a rewrite. Levels
//! `on` | `off`, tenant band only, ON by default.
//!
//! The dial's safe side is ON, so the posture mirrors the interception mode's:
//!
//! - An authoritative no-row answer ⇒ **`on`**, whatever level rode along, so a
//!   coord that does not declare the domain's default (and would answer its
//!   generic `off`) cannot switch the guard off for a tenant that never asked.
//! - An explicit `off` row ⇒ **`off`**; explicit `on` ⇒ **`on`**; any other
//!   explicit level ⇒ **`unrecognised`**, which behaves as on and is reported.
//! - A poll ERROR, a 401, a 404 and "not paired yet" keep LAST-GOOD: none of
//!   them is a statement about the tenant.
//! - Before this process's first answer: the level the previous process last
//!   got **for the same coord and tenant**, else **`on`**. The last answer is
//!   persisted because an opted-out tenant must not get the guard back merely
//!   because a runner restarted while coord was unreachable
//!   (`engineering-priorities` `capability-ships-enabled`).
//!
//! Read at SPAWN by `session::claude_hook`, so a flip reaches terminals and
//! sessions started after it, never an open one.

use std::path::Path;
use std::sync::{OnceLock, RwLock};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::{
    fetch_fleet_policy_with, is_new_outcome, level_outcome_for_error, plan_capture_log_key,
    FetchError, FleetPolicyResponse, PollOutcome, RESOLVED_SCOPE_NONE,
};
use crate::egress::ScopeKey;

/// Data, not schema: opaque TEXT on coord's side, so a typo here is a permanent
/// no-row read.
pub(super) const DOMAIN: &str = "command_safety_rewrite";

/// What the cache holds with no answer at all, and on an authoritative no-row
/// answer.
pub(super) const DEFAULT: CommandSafetyRewriteLevel = CommandSafetyRewriteLevel::On;

/// The last-good store, beside the briefing store. Per runner instance, for the
/// reason `briefing_store_path` gives.
const STORE_FILE: &str = "command-safety-rewrite.cache.json";

/// The resolved level: three values, two behaviours (module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandSafetyRewriteLevel {
    /// Explicit `on`, the no-row default, or no answer.
    On,
    /// Explicit `off` — the only way to remove the guard from the carrier.
    Off,
    /// An explicit level that is neither. Behaves as [`Self::On`].
    Unrecognised,
}

impl CommandSafetyRewriteLevel {
    /// Wire/report word. `unrecognised` is a report word only, and
    /// [`Self::parse`] maps it back to itself, so a round trip is lossless.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
            Self::Unrecognised => "unrecognised",
        }
    }

    /// Normalize coord's `effective_level` (trimmed, case-insensitive). PURE.
    fn parse(raw: Option<&str>) -> Self {
        match raw.unwrap_or_default().trim().to_ascii_lowercase().as_str() {
            "on" => Self::On,
            "off" => Self::Off,
            _ => Self::Unrecognised,
        }
    }

    /// Whether the carrier registers the `PreToolUse` `Bash` guard.
    pub(crate) fn guard_active(self) -> bool {
        self != Self::Off
    }
}

/// The cache: the level, and whether coord has answered THIS process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CommandSafetyDial {
    pub(crate) level: CommandSafetyRewriteLevel,
    /// Set by the first 2xx and never reset: later failures keep last-good.
    /// `false` with a level other than the default means it was restored.
    pub(crate) answered: bool,
}

const UNANSWERED: CommandSafetyDial = CommandSafetyDial {
    level: DEFAULT,
    answered: false,
};

/// The persisted last answer, and who it is about.
#[derive(Debug, Serialize, Deserialize)]
struct Stored {
    scope: ScopeKey,
    level: String,
}

fn cache() -> &'static RwLock<CommandSafetyDial> {
    static CACHE: OnceLock<RwLock<CommandSafetyDial>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(initial()))
}

/// Test builds never touch the real config dir or credentials.
#[cfg(test)]
fn initial() -> CommandSafetyDial {
    UNANSWERED
}

#[cfg(not(test))]
fn initial() -> CommandSafetyDial {
    use crate::secure_storage::StoredTokenRead;
    let Some(path) = store_path() else {
        return UNANSWERED;
    };
    let (base, _source) = qontinui_runner_lib::profiles::coord_base_with_source();
    // The tenant whose credential the poll presents.
    let tenant = match crate::auth::AuthManager::new().probe_access_token() {
        StoredTokenRead::Present(token) => crate::auth::jwt_tenant_claim(&token),
        _ => None,
    };
    restore(&path, &ScopeKey::new(&base, tenant))
}

/// The cache's starting state from the store at `path`. READS ONLY: a missing
/// file is first boot. A level is restored only for the coord it came from, and
/// never for a tenant known to be another one; a tenant this process cannot name
/// right now does not veto it, because forgetting an opt-out is the failure this
/// exists to prevent.
fn restore(path: &Path, current: &ScopeKey) -> CommandSafetyDial {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return UNANSWERED;
    };
    let stored = match serde_json::from_str::<Stored>(&raw) {
        Ok(stored) => stored,
        Err(e) => {
            warn!("{DOMAIN}: persisted level unreadable, starting on the default: {e}");
            return UNANSWERED;
        }
    };
    let other_tenant = matches!(
        (stored.scope.tenant_id, current.tenant_id),
        (Some(a), Some(b)) if a != b
    );
    if stored.scope.coord_base != current.coord_base || other_tenant {
        return UNANSWERED;
    }
    CommandSafetyDial {
        level: CommandSafetyRewriteLevel::parse(Some(&stored.level)),
        answered: false,
    }
}

/// Write the store, answering whether it holds the level now. A failure never
/// touches the in-memory level; the next answered tick tries again.
fn persist(path: &Path, scope: ScopeKey, level: CommandSafetyRewriteLevel) -> bool {
    let stored = Stored {
        scope,
        level: level.as_str().to_string(),
    };
    let written = serde_json::to_vec(&stored)
        .map_err(std::io::Error::from)
        .and_then(|body| {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            crate::fs_atomic::atomic_write(path, &body)
        });
    if let Err(e) = &written {
        warn!("{DOMAIN}: persisting the level failed, retrying on the next poll: {e}");
    }
    written.is_ok()
}

fn store_path() -> Option<std::path::PathBuf> {
    crate::settings::resolve_config_dir()
        .ok()
        .map(|(dir, _source)| dir.join(STORE_FILE))
}

/// The dial right now, level and answered bit from ONE read. Lock-only after
/// the first call in a process, which reads the store. A poisoned lock still
/// yields the value it holds: the state is `Copy` and replaced whole.
pub(crate) fn current() -> CommandSafetyDial {
    *cache().read().unwrap_or_else(|p| p.into_inner())
}

fn set(dial: CommandSafetyDial) {
    *cache().write().unwrap_or_else(|p| p.into_inner()) = dial;
}

/// Classify a 2xx body. PURE.
fn outcome_for_body(body: &FleetPolicyResponse) -> PollOutcome {
    if body.resolved_scope.as_deref().map(str::trim) == Some(RESOLVED_SCOPE_NONE) {
        return PollOutcome::UpdatedNoRow;
    }
    let level = CommandSafetyRewriteLevel::parse(body.effective_level.as_deref());
    PollOutcome::Updated(level.as_str().to_string())
}

/// Map a fetch failure onto this domain's outcome. PURE. A 401 or 404 KEEPS
/// last-good rather than resetting (module docs).
fn outcome_for_error(err: FetchError) -> PollOutcome {
    match err {
        FetchError::AuthOrAbsent(status) => PollOutcome::Kept(format!(
            "coord answered {status}, which says nothing about the tenant's policy"
        )),
        other => level_outcome_for_error(other),
    }
}

/// The level `outcome` establishes, or `None` for no write at all. PURE.
fn level_for(outcome: &PollOutcome) -> Option<CommandSafetyRewriteLevel> {
    match outcome {
        PollOutcome::Updated(level) => Some(CommandSafetyRewriteLevel::parse(Some(level))),
        PollOutcome::UpdatedNoRow => Some(DEFAULT),
        PollOutcome::ResetOff(_) | PollOutcome::SkippedNoJwt | PollOutcome::Kept(_) => None,
    }
}

/// Apply one poll outcome to the cache, answering the level it wrote.
fn apply(outcome: &PollOutcome) -> Option<CommandSafetyRewriteLevel> {
    let level = level_for(outcome)?;
    set(CommandSafetyDial {
        level,
        answered: true,
    });
    Some(level)
}

/// The scope the store last held an answer for in this process, with its level:
/// what makes the write happen on a change rather than on every tick.
type Persisted = Option<(ScopeKey, CommandSafetyRewriteLevel)>;

/// What one poll loop remembers between ticks.
#[derive(Default)]
pub(super) struct PollMemory {
    logged: Option<String>,
    persisted: Persisted,
}

/// One tick: poll, apply, persist a changed answer, log a transition once.
pub(super) async fn poll_once(memory: &mut PollMemory) {
    let (outcome, scope) = fetch().await;
    if let (Some(level), Some(scope)) = (apply(&outcome), scope) {
        let answer = Some((scope.clone(), level));
        if memory.persisted != answer
            && store_path().is_some_and(|path| persist(&path, scope, level))
        {
            memory.persisted = answer;
        }
    }

    let key = plan_capture_log_key(&outcome);
    if !is_new_outcome(memory.logged.as_ref(), &key) {
        return;
    }
    memory.logged = Some(key);
    let level = current().level;
    match &outcome {
        PollOutcome::Updated(_) | PollOutcome::UpdatedNoRow => info!(
            "fleet_policy_poller: {DOMAIN} = {} ({}): new sessions' carrier {} the PreToolUse \
             Bash guard",
            level.as_str(),
            if outcome == PollOutcome::UpdatedNoRow {
                "no row: domain default"
            } else {
                "explicit row"
            },
            if level.guard_active() {
                "registers"
            } else {
                "omits"
            }
        ),
        PollOutcome::SkippedNoJwt => info!(
            "fleet_policy_poller: no device JWT yet (unpaired), skipping the {DOMAIN} poll; \
             level stays {}",
            level.as_str()
        ),
        PollOutcome::ResetOff(_) | PollOutcome::Kept(_) => warn!(
            "fleet_policy_poller: {DOMAIN} not answered ({outcome:?}); level stays {}",
            level.as_str()
        ),
    }
}

/// Ask coord, with the scope a 2xx answer is about.
async fn fetch() -> (PollOutcome, Option<ScopeKey>) {
    let jwt = match crate::auth::AuthManager::new().get_access_token() {
        Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => return (outcome_for_error(FetchError::NoJwt), None),
    };
    match fetch_fleet_policy_with(DOMAIN, &jwt).await {
        Ok((body, base)) => (
            outcome_for_body(&body),
            Some(ScopeKey::new(&base, crate::auth::jwt_tenant_claim(&jwt))),
        ),
        Err(e) => (outcome_for_error(e), None),
    }
}

/// Test-only RAII pin over the cache, which `claude_hook::materialize` reads.
/// Serializes every test that pins it and restores the unanswered default on
/// drop. Takes the hierarchy root (`env_lock`) beneath its own mutex, like
/// [`super::PlanCaptureLevelPin`]: a pin without it can AB/BA-deadlock
/// `cargo test`.
#[cfg(test)]
pub(crate) struct CommandSafetyRewritePin(#[allow(dead_code)] crate::test_env::TestLockGuard);

#[cfg(test)]
impl CommandSafetyRewritePin {
    /// Pin `level` as an AUTHORITATIVE answer.
    pub(crate) fn set(&self, level: CommandSafetyRewriteLevel) {
        set(CommandSafetyDial {
            level,
            answered: true,
        });
    }
}

#[cfg(test)]
impl Drop for CommandSafetyRewritePin {
    fn drop(&mut self) {
        set(UNANSWERED);
    }
}

/// Acquire the pin, starting from the unanswered default.
#[cfg(test)]
pub(crate) fn pin_for_test() -> CommandSafetyRewritePin {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let pin = CommandSafetyRewritePin(crate::test_env::hierarchy_lock(&LOCK));
    set(UNANSWERED);
    pin
}

#[cfg(test)]
mod tests {
    use super::CommandSafetyRewriteLevel::{Off, On, Unrecognised};
    use super::*;

    #[test]
    fn only_an_explicit_off_turns_the_guard_off() {
        assert_eq!(DOMAIN, "command_safety_rewrite");
        for (raw, want) in [
            (Some("on"), On),
            (Some(" ON "), On),
            (Some("off"), Off),
            (Some(" Off"), Off),
            (Some("banana"), Unrecognised),
            (Some("  "), Unrecognised),
            (None, Unrecognised),
        ] {
            let level = CommandSafetyRewriteLevel::parse(raw);
            assert_eq!(level, want, "{raw:?}");
            assert_eq!(level.guard_active(), want != Off, "{raw:?}");
            // The report word survives the cache's and the store's strings.
            assert_eq!(
                CommandSafetyRewriteLevel::parse(Some(level.as_str())),
                level
            );
        }
    }

    #[test]
    fn a_2xx_is_the_tenants_level_and_no_row_is_the_runners_default() {
        let level = |raw: &str| {
            let body = serde_json::from_str::<FleetPolicyResponse>(raw).unwrap();
            level_for(&outcome_for_body(&body))
        };
        for (raw, want) in [
            (r#"{"effective_level":"off","resolved_scope":"none"}"#, On),
            (r#"{"effective_level":"on","resolved_scope":"none"}"#, On),
            (
                r#"{"effective_level":"off","resolved_scope":"tenant"}"#,
                Off,
            ),
            (r#"{"effective_level":"on","resolved_scope":"tenant"}"#, On),
            (
                r#"{"effective_level":"maybe","resolved_scope":"tenant"}"#,
                Unrecognised,
            ),
        ] {
            assert_eq!(level(raw), Some(want), "{raw}");
        }
    }

    /// The loop's cache effect: only a 2xx writes, and a failure after an
    /// explicit `off` leaves it `off`.
    #[test]
    fn a_failed_poll_keeps_the_last_answer() {
        let _pin = pin_for_test();
        let failures = || {
            [
                FetchError::AuthOrAbsent(401),
                FetchError::AuthOrAbsent(404),
                FetchError::Failed("request: dns".into()),
                FetchError::NoJwt,
            ]
            .map(outcome_for_error)
        };
        for outcome in failures() {
            assert_eq!(apply(&outcome), None, "{outcome:?}");
            assert_eq!(current(), UNANSWERED, "{outcome:?}");
        }
        assert_eq!(apply(&PollOutcome::Updated("off".into())), Some(Off));
        let off = CommandSafetyDial {
            level: Off,
            answered: true,
        };
        assert_eq!(current(), off);
        for outcome in failures() {
            assert_eq!(apply(&outcome), None, "{outcome:?}");
            assert_eq!(current(), off, "{outcome:?}");
        }
        assert_eq!(apply(&PollOutcome::UpdatedNoRow), Some(On));
    }

    /// Off, then a restart, then no answer: still off. And an answer about
    /// another coord or tenant is not this one's.
    #[test]
    fn a_restart_keeps_the_last_answer_for_the_same_coord_and_tenant() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent-yet").join(STORE_FILE);
        let (a, b) = (uuid::Uuid::from_u128(0xa), uuid::Uuid::from_u128(0xb));
        let here = ScopeKey::new("https://coord.example/", Some(a));
        assert_eq!(restore(&path, &here), UNANSWERED, "first boot");
        assert!(!path.parent().unwrap().exists(), "a read creates nothing");

        // A write that fails says so, so the loop tries again.
        let blocked = dir.path().join("a-file");
        std::fs::write(&blocked, "").unwrap();
        assert!(!persist(&blocked.join(STORE_FILE), here.clone(), Off));

        assert!(persist(&path, here.clone(), Off));
        let restored = CommandSafetyDial {
            level: Off,
            answered: false,
        };
        assert_eq!(restore(&path, &here), restored);
        let unnamed = ScopeKey::new("https://coord.example", None);
        assert_eq!(restore(&path, &unnamed), restored);
        for other in [
            ScopeKey::new("https://coord.example", Some(b)),
            ScopeKey::new("https://elsewhere.example", Some(a)),
        ] {
            assert_eq!(restore(&path, &other), UNANSWERED, "{other:?}");
        }

        std::fs::write(&path, "{ torn").unwrap();
        assert_eq!(restore(&path, &here), UNANSWERED);
    }

    /// The config report's view follows the cache.
    #[test]
    fn the_dial_snapshot_reports_the_level_and_the_answer() {
        let pin = pin_for_test();
        let read = || {
            let d = super::super::dial_snapshot();
            assert_eq!(d.command_safety_rewrite_default, "on");
            (
                d.command_safety_rewrite_level,
                d.command_safety_rewrite_guard_active,
                d.command_safety_rewrite_answered,
            )
        };
        assert_eq!(read(), ("on", true, false));
        pin.set(Off);
        assert_eq!(read(), ("off", false, true));
        pin.set(Unrecognised);
        assert_eq!(read(), ("unrecognised", true, true));
    }
}
