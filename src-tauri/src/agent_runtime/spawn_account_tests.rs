#![cfg(test)]

use crate::ai_provider::config::test_support::dir_with_live_credentials;
use crate::ai_provider::config::ResolvedConfigDirRestore;
use crate::ai_provider::{set_resolved_config_dir, AccountChoice, ClaudeConfigDirSource};
use crate::settings::AccountSelectionMode;

/// **A spawn with no pin runs under its OWN pick.** A sibling's draw lands
/// in `RESOLVED_CONFIG_DIR` between this spawn's pick and its resolution
/// (the interleaving that concentrated a burst on one account); the spawn
/// still resolves to its own draw, reports `picked_for_this_spawn`, and
/// records no pin. A caller's pin takes no pick and is recorded as the pin.
#[tokio::test(flavor = "multi_thread")]
async fn an_unpinned_spawn_resolves_its_own_pick_not_the_global() {
    let _amb = crate::test_env::isolated_ambient();
    let _fleet = crate::mcp::fleet_policy_poller::pin_account_selection_for_test(Some(
        AccountSelectionMode::WeightedRandom,
    ));
    let (_mine_guard, mine) = dir_with_live_credentials();
    let (_sibling_guard, sibling) = dir_with_live_credentials();
    let _restore = ResolvedConfigDirRestore::capture();

    let drawn = mine.clone();
    let raced = sibling.clone();
    let own = super::resolve_account_for_spawn_with(None, move || {
        set_resolved_config_dir(Some(drawn.clone()));
        set_resolved_config_dir(Some(raced));
        Some(drawn)
    })
    .await;
    assert_eq!(own.dir.as_deref(), Some(mine.as_str()));
    assert_eq!(own.source, ClaudeConfigDirSource::PickedForThisSpawn);
    assert_eq!(own.choice.as_ref().and_then(AccountChoice::pin), None);

    // A flag, not a panic: a panicking pick surfaces as a JoinError that the
    // resolver's fallback absorbs by resolving the pin alone, so a panic here
    // could never fail the test.
    let picked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let picked_in_pick = picked.clone();
    let pinned = super::resolve_account_for_spawn_with(
        Some(AccountChoice::Pinned(sibling.clone())),
        move || {
            picked_in_pick.store(true, std::sync::atomic::Ordering::SeqCst);
            None
        },
    )
    .await;
    assert!(
        !picked.load(std::sync::atomic::Ordering::SeqCst),
        "a pinned spawn must not take a pick"
    );
    assert_eq!(pinned.dir.as_deref(), Some(sibling.as_str()));
    assert_eq!(pinned.source, ClaudeConfigDirSource::RequestOverride);
    assert_eq!(
        pinned.choice.as_ref().and_then(AccountChoice::pin),
        Some(sibling.as_str())
    );
}
