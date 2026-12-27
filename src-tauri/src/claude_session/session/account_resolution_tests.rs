use crate::ai_provider::config::test_support::dir_with_live_credentials;
use crate::ai_provider::config::ResolvedConfigDirRestore;
use crate::ai_provider::{set_resolved_config_dir, AccountChoice, ClaudeConfigDirSource};
use crate::execution_context::AiSessionContext;
use crate::settings::{AccountSelectionMode, ClaudeCliSettings};

fn auto_mode_cli() -> ClaudeCliSettings {
    ClaudeCliSettings {
        account_selection_mode: AccountSelectionMode::WeightedRandom,
        account_selection_pinned: false,
        config_dir: None,
        ..Default::default()
    }
}

/// **`ClaudeSession::spawn` runs under its own account, not the global.**
/// With no choice on the ctx it takes a fresh pick of its own and holds it
/// even when a sibling's draw rewrites `RESOLVED_CONFIG_DIR` in between;
/// with the caller's pick on the ctx (a subtask dispatch's) it takes that,
/// takes no pick, and the global's sibling draw does not move it.
#[test]
fn claude_session_spawn_resolves_its_own_account_not_the_global() {
    let _fleet = crate::mcp::fleet_policy_poller::pin_account_selection_for_test(Some(
        AccountSelectionMode::WeightedRandom,
    ));
    let (_mine_guard, mine) = dir_with_live_credentials();
    let (_sibling_guard, sibling) = dir_with_live_credentials();
    let _restore = ResolvedConfigDirRestore::capture();

    let ctx = AiSessionContext::setup("task-session", "Session");
    let drawn = mine.clone();
    let raced = sibling.clone();
    let own = super::ClaudeSession::resolve_account(&auto_mode_cli(), Some(&ctx), move || {
        set_resolved_config_dir(Some(drawn.clone()));
        set_resolved_config_dir(Some(raced));
        Some(drawn)
    });
    assert_eq!(own.dir.as_deref(), Some(mine.as_str()));
    assert_eq!(own.source, ClaudeConfigDirSource::PickedForThisSpawn);

    let mut picked = ctx.clone();
    picked.account = Some(AccountChoice::Picked(mine.clone()));
    set_resolved_config_dir(Some(sibling));
    let carried = super::ClaudeSession::resolve_account(&auto_mode_cli(), Some(&picked), || {
        panic!("a ctx that carries a choice must not take another pick")
    });
    assert_eq!(carried.dir, Some(mine));
    assert_eq!(carried.source, ClaudeConfigDirSource::PickedForThisSpawn);
}

/// **An ambient resume takes no pick.** A ctx asking to inherit the ambient
/// account (and carrying none) resolves the no-choice arm — here nothing,
/// so the child sets no `CLAUDE_CONFIG_DIR` — instead of drawing an
/// account whose dir does not hold the transcript. A ctx that carries an
/// account ignores the flag.
#[test]
fn an_ambient_resume_takes_no_pick() {
    let _fleet = crate::mcp::fleet_policy_poller::pin_account_selection_for_test(Some(
        AccountSelectionMode::WeightedRandom,
    ));
    let (_mine_guard, mine) = dir_with_live_credentials();
    let mut ctx = AiSessionContext::setup("task-ambient", "Ambient");
    ctx.inherit_ambient_account = true;
    let ambient = super::ClaudeSession::resolve_account(&auto_mode_cli(), Some(&ctx), || {
        panic!("an ambient resume must not take a pick")
    });
    assert_eq!(ambient.choice, None);
    assert_eq!(ambient.dir, None);

    ctx.account = Some(AccountChoice::Pinned(mine.clone()));
    let pinned = super::ClaudeSession::resolve_account(&auto_mode_cli(), Some(&ctx), || {
        panic!("a ctx that carries a choice must not take another pick")
    });
    assert_eq!(pinned.dir, Some(mine));
}

/// **A worktree promotion respawns on the account the session ran under.**
/// A carried pin or pick rides the ctx; a session whose child inherited
/// the ambient default asks to inherit it again, so the respawn takes no
/// fresh pick (`resolve_account` panics on a pick here if it does).
#[test]
fn a_worktree_promotion_keeps_the_account_including_the_ambient_default() {
    let _fleet = crate::mcp::fleet_policy_poller::pin_account_selection_for_test(Some(
        AccountSelectionMode::WeightedRandom,
    ));
    let (_mine_guard, mine) = dir_with_live_credentials();
    let ctx = AiSessionContext::setup("task-promote", "Promote");

    let ambient = super::ClaudeSession::promotion_session_ctx(None, Some(ctx.clone()))
        .expect("a ctx stays a ctx");
    assert!(ambient.inherit_ambient_account);
    assert_eq!(ambient.account, None);
    let resolved = super::ClaudeSession::resolve_account(&auto_mode_cli(), Some(&ambient), || {
        panic!("promoting an ambient session must not take a fresh pick")
    });
    assert_eq!(resolved.dir, None);

    let picked = super::ClaudeSession::promotion_session_ctx(
        Some(AccountChoice::Picked(mine.clone())),
        Some(ctx),
    )
    .expect("a ctx stays a ctx");
    assert!(!picked.inherit_ambient_account);
    assert_eq!(picked.account, Some(AccountChoice::Picked(mine)));
    assert!(super::ClaudeSession::promotion_session_ctx(None, None).is_none());
}

/// **A respawn re-carries a caller pin as a pin and the runner's own pick
/// as a pick.** A worktree promotion of a caller-pinned session must stay
/// `Pinned`; a session that ran on its own pick (or a fallback) must be
/// re-carried as `Picked`, so the respawn re-checks its credentials and
/// `.pin()` does not report the runner's choice as a caller's. An ambient
/// child carries nothing.
#[test]
fn a_respawn_carries_a_pin_as_a_pin_and_a_pick_as_a_pick() {
    use crate::ai_provider::ResolvedSpawnAccount;
    let carry = |choice: Option<AccountChoice>, dir: Option<&str>, source| {
        super::ClaudeSession::carried_account(&ResolvedSpawnAccount {
            choice,
            dir: dir.map(str::to_string),
            source,
        })
    };
    assert_eq!(
        carry(
            Some(AccountChoice::Pinned("/acct/pinned".into())),
            Some("/acct/pinned"),
            ClaudeConfigDirSource::RequestOverride,
        ),
        Some(AccountChoice::Pinned("/acct/pinned".into()))
    );
    assert_eq!(
        carry(
            Some(AccountChoice::Picked("/acct/picked".into())),
            Some("/acct/picked"),
            ClaudeConfigDirSource::PickedForThisSpawn,
        ),
        Some(AccountChoice::Picked("/acct/picked".into()))
    );
    assert_eq!(
        carry(
            None,
            Some("/acct/configured"),
            ClaudeConfigDirSource::LeastUsageConfigDirFallback,
        ),
        Some(AccountChoice::Picked("/acct/configured".into()))
    );
    assert_eq!(
        carry(
            Some(AccountChoice::Picked("/acct/dead".into())),
            None,
            ClaudeConfigDirSource::RejectedNoCredentials,
        ),
        None
    );
}

/// **A rate-limited ambient child rotates away from the ambient dir**
/// instead of giving up: with no resolved dir, the dir cooled and rotated
/// away from is the ambient default; a resolved dir wins; no alternative
/// (or nothing nameable) is no restart.
#[test]
fn a_rate_limited_ambient_child_rotates_away_from_the_ambient_dir() {
    use std::path::PathBuf;
    let ambient = PathBuf::from("/home/u/.claude");
    let rotation =
        super::ClaudeSession::rate_limit_rotation(None, Some(ambient.clone()), |limited| {
            assert_eq!(
                limited,
                Some("/home/u/.claude"),
                "the ambient dir is cooled"
            );
            Some("/acct/next".to_string())
        });
    assert_eq!(
        rotation,
        Some(("/home/u/.claude".to_string(), "/acct/next".to_string()))
    );

    let resolved = super::ClaudeSession::rate_limit_rotation(
        Some("/acct/ran"),
        Some(ambient.clone()),
        |limited| {
            assert_eq!(limited, Some("/acct/ran"));
            Some("/acct/next".to_string())
        },
    );
    assert_eq!(
        resolved,
        Some(("/acct/ran".to_string(), "/acct/next".to_string()))
    );

    assert_eq!(
        super::ClaudeSession::rate_limit_rotation(None, Some(ambient), |_| None),
        None
    );
    assert_eq!(
        super::ClaudeSession::rate_limit_rotation(None, None, |_| {
            panic!("nothing nameable: no rotation is attempted")
        }),
        None
    );
}
