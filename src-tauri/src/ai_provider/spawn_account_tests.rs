//! Tests of [`spawn_account_ready`] and [`spawn_account_refusal`] (plan
//! `2026-11-03-a-runner-with-no-logged-in-claude-account-keeps-an-open-agent-lane-so-coord-burns-spawns-on-it`
//! Phase 2).
//!
//! Every fixture test holds the fleet pin and an isolated ambient for its whole
//! body, plus [`ResolvedConfigDirRestore`], because all three name process-global
//! state the predicate reads. On Windows `dirs` answers the REAL profile whatever
//! HOME and USERPROFILE say, which leaves three doors to the box's own accounts.
//! [`Arranged`] closes two: an instance root moves the machine-global roster into
//! the fixture, and an existing `$CLAUDE_CONFIG_DIR` credentials file is the
//! default location's first hit, so a dead one there hides the real
//! `~/.claude/.credentials.json`. The third stays open: `claude_oauth_token`
//! also reads a long-lived `CLAUDE_CODE_OAUTH_TOKEN` from the real
//! `~/.claude/settings.json`, and a box that has one there fails [`arrange`]'s
//! premise assertion by name.
//!
//! macOS is out: its default-location check also reads the real login Keychain,
//! which nothing here can isolate.

use super::account_usage::{first_credentialed_account, pick_best_account};
use super::config::test_support::{clear_cooldown, dir_with_live_credentials};
use super::config::{
    get_resolved_config_dir, mark_account_rate_limited_with_duration, set_resolved_config_dir,
    spawn_account_ready, spawn_account_refusal, ResolvedConfigDirRestore,
};
use super::oauth_refresh::default_location_has_valid_credentials;
use crate::claude_accounts::ClaudeAccountsFile;
use crate::model_gateway::ModelGatewaySettings;
use crate::settings::AccountSelectionMode;
use tempfile::TempDir;

const MODES: [AccountSelectionMode; 5] = [
    AccountSelectionMode::Manual,
    AccountSelectionMode::LeastUsage,
    AccountSelectionMode::HighestExpectedUsage,
    AccountSelectionMode::WeightedRandom,
    AccountSelectionMode::AlternatingHandoff,
];

/// A config dir whose login is past expiry with no refresh token, so the check
/// rejects it and queues no refresh.
fn dir_with_dead_credentials() -> (TempDir, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    write_dead_credentials(dir.path());
    let path = dir.path().to_string_lossy().to_string();
    (dir, path)
}

fn write_dead_credentials(dir: &std::path::Path) {
    let body = serde_json::json!({
        "claudeAiOauth": {
            "accessToken": "sk-oauth-test",
            "refreshToken": "",
            "expiresAt": 1_000,
            "scopes": ["user:inference"],
        }
    });
    std::fs::write(dir.join(".credentials.json"), body.to_string()).expect("write");
}

fn point_default_location_at(dir: &str) {
    std::env::set_var("CLAUDE_CONFIG_DIR", dir);
}

/// The shared fixture: no login at the default location, an empty roster.
/// Fields drop in declaration order, so the published pick is restored before
/// any temp dir goes, and the env lock is released last.
struct Arranged {
    _restore: ResolvedConfigDirRestore,
    dead_default: (TempDir, String),
    live_default: (TempDir, String),
    _guards: (
        crate::mcp::fleet_policy_poller::AccountSelectionPin,
        qontinui_runner_lib::ambient::test_support::IsolatedAmbient,
    ),
}

fn arrange() -> Arranged {
    // The annotation names `IsolatedAmbient`, which is how
    // `env_write_lock_guard` sees that this body holds the env lock.
    let guards: (
        crate::mcp::fleet_policy_poller::AccountSelectionPin,
        qontinui_runner_lib::ambient::test_support::IsolatedAmbient,
    ) = crate::mcp::fleet_policy_poller::isolated_ambient_with_fleet_pin();
    std::env::set_var("QONTINUI_INSTANCE_ROOT", guards.1.dir().join("subject"));
    let dead_default = dir_with_dead_credentials();
    let live_default = dir_with_live_credentials();
    point_default_location_at(&dead_default.1);
    assert!(
        !default_location_has_valid_credentials(),
        "the premise: this fixture has no ambient login. On Windows, look for a \
         CLAUDE_CODE_OAUTH_TOKEN in the real ~/.claude/settings.json"
    );
    Arranged {
        _restore: ResolvedConfigDirRestore::capture(),
        dead_default,
        live_default,
        _guards: guards,
    }
}

fn write_roster(mode: AccountSelectionMode, dirs: &[String], config_dir: Option<&str>) {
    crate::claude_accounts::save(&ClaudeAccountsFile {
        claude_config_dirs: dirs.to_vec(),
        account_selection_mode: mode,
        account_selection_pinned: true,
        config_dir: config_dir.map(str::to_string),
        ..Default::default()
    })
    .expect("write the fixture roster");
}

/// What the spawn seams decide: the production resolution, pick included, then
/// the refusal helper.
async fn the_spawn_would_proceed() -> bool {
    let resolved = crate::agent_runtime::resolve_account_for_spawn(None).await;
    spawn_account_refusal(resolved.dir.as_deref()).is_none()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Roster {
    Empty,
    Invalid,
    /// A dead account, then a live one.
    OneValid,
    /// Two live accounts, both rate-limited.
    AllCooled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigDir {
    Absent,
    Invalid,
    Valid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gateway {
    None,
    Valid,
    Unresolved,
}

fn set_gateway(gateway: Gateway) {
    use crate::model_gateway::{gateway_dir, resolution, write_marker_at, Resolution};
    let declared = ModelGatewaySettings {
        base_url: Some("https://spawn-account-parity-gw.example.com".to_string()),
        api_key_helper: Some("echo parity-key".to_string()),
        ..Default::default()
    };
    let saved = if gateway == Gateway::Valid {
        declared.clone()
    } else {
        ModelGatewaySettings::default()
    };
    crate::settings::save_model_gateway(saved).expect("declare or clear the fixture gateway");
    if gateway == Gateway::Unresolved {
        // The marker with no declaration: a settings reset.
        let resolved = declared.resolve().expect("valid").expect("declared");
        write_marker_at(&gateway_dir().expect("gateway dir"), &resolved).expect("marker");
    }
    let live = resolution();
    assert!(
        matches!(
            (gateway, &live),
            (Gateway::None, Resolution::NoGateway)
                | (Gateway::Valid, Resolution::Gateway(_))
                | (Gateway::Unresolved, Resolution::Unresolved(_))
        ),
        "{gateway:?} arranged as {live:?}"
    );
}

/// Every selection mode × roster × `config_dir` × default location × gateway.
/// `spawn_account_ready` agrees with the spawn's own resolution and with a
/// hand-derived answer, `first_credentialed_account` answers `Some` exactly
/// when the picker does, and no readiness read moves the published pick.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the default-location check reads the real login Keychain on macOS"
)]
fn spawn_account_ready_agrees_with_the_spawn_across_the_whole_table() {
    let fx = arrange();
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let (_dead, dead) = dir_with_dead_credentials();
    let (_live, live) = dir_with_live_credentials();
    let (_cooled_a, cooled_a) = dir_with_live_credentials();
    let (_cooled_b, cooled_b) = dir_with_live_credentials();
    let (_config_dead, config_dead) = dir_with_dead_credentials();
    let (_config_live, config_live) = dir_with_live_credentials();
    for dir in [&cooled_a, &cooled_b] {
        mark_account_rate_limited_with_duration(dir, std::time::Duration::from_secs(3600));
    }
    let published = Some("/qontinui-test/a-sibling-pick".to_string());

    let (mut rows, mut ready_rows) = (0usize, 0usize);
    for gateway in [Gateway::None, Gateway::Valid, Gateway::Unresolved] {
        set_gateway(gateway);
        for default_live in [false, true] {
            point_default_location_at(if default_live {
                &fx.live_default.1
            } else {
                &fx.dead_default.1
            });
            for mode in MODES {
                for roster in [
                    Roster::Empty,
                    Roster::Invalid,
                    Roster::OneValid,
                    Roster::AllCooled,
                ] {
                    let dirs = match roster {
                        Roster::Empty => vec![],
                        Roster::Invalid => vec![dead.clone()],
                        Roster::OneValid => vec![dead.clone(), live.clone()],
                        Roster::AllCooled => vec![cooled_a.clone(), cooled_b.clone()],
                    };
                    for config_dir in [ConfigDir::Absent, ConfigDir::Invalid, ConfigDir::Valid] {
                        write_roster(
                            mode,
                            &dirs,
                            match config_dir {
                                ConfigDir::Absent => None,
                                ConfigDir::Invalid => Some(&config_dead),
                                ConfigDir::Valid => Some(&config_live),
                            },
                        );
                        let case = format!(
                            "gateway={gateway:?} default_live={default_live} mode={mode:?} \
                             roster={roster:?} config_dir={config_dir:?}"
                        );
                        let roster_answers = matches!(roster, Roster::OneValid | Roster::AllCooled)
                            && mode != AccountSelectionMode::Manual;
                        // An auto mode whose pick finds nothing falls back to
                        // `config_dir`; one whose pick found an account never
                        // reads it, and that account is live.
                        let expected = gateway != Gateway::None
                            || default_live
                            || roster_answers
                            || config_dir == ConfigDir::Valid;

                        set_resolved_config_dir(published.clone());
                        let ready = spawn_account_ready();
                        let first = first_credentialed_account();
                        assert_eq!(
                            get_resolved_config_dir(),
                            published,
                            "a readiness read must not publish: {case}"
                        );
                        assert_eq!(ready, expected, "spawn_account_ready: {case}");
                        assert_eq!(
                            rt.block_on(the_spawn_would_proceed()),
                            ready,
                            "the spawn disagreed: {case}"
                        );
                        assert_eq!(
                            pick_best_account().is_some(),
                            first.is_some(),
                            "the picker disagreed: {case}"
                        );
                        rows += 1;
                        ready_rows += usize::from(ready);
                    }
                }
            }
        }
    }
    for dir in [&cooled_a, &cooled_b] {
        clear_cooldown(dir);
    }
    assert_eq!(rows, 3 * 2 * 5 * 4 * 3, "the table ran in full");
    assert!(
        ready_rows > 0 && ready_rows < rows,
        "a table with one answer proves nothing: {ready_rows} of {rows} ready"
    );
}

/// Asking must not move the displayed pick. The control shows a pick here WOULD
/// move it.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the default-location check reads the real login Keychain on macOS"
)]
fn a_readiness_read_leaves_the_published_pick_alone() {
    let _fx = arrange();
    let (_login, login) = dir_with_live_credentials();
    write_roster(
        AccountSelectionMode::WeightedRandom,
        std::slice::from_ref(&login),
        None,
    );
    for published in [None, Some("/qontinui-test/another-account".to_string())] {
        set_resolved_config_dir(published.clone());
        assert!(spawn_account_ready());
        assert_eq!(get_resolved_config_dir(), published);
    }
    pick_best_account();
    assert_eq!(get_resolved_config_dir(), Some(login));
}

/// `/login` writes into a roster dir, not `~/.claude`, and a box doing no work
/// never reaches a pick, so the next readiness read has to see it by itself.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the default-location check reads the real login Keychain on macOS"
)]
fn a_first_login_into_a_roster_dir_reads_ready_on_the_next_call() {
    let _fx = arrange();
    let account = tempfile::tempdir().expect("tempdir");
    write_roster(
        AccountSelectionMode::AlternatingHandoff,
        &[account.path().to_string_lossy().to_string()],
        None,
    );
    set_resolved_config_dir(None);
    assert!(!spawn_account_ready(), "never logged in");

    let (_login, login) = dir_with_live_credentials();
    std::fs::copy(
        std::path::Path::new(&login).join(".credentials.json"),
        account.path().join(".credentials.json"),
    )
    .expect("log in");
    assert!(spawn_account_ready());

    write_dead_credentials(account.path());
    assert!(
        !spawn_account_ready(),
        "and an expired login reads not ready"
    );
}

/// The detail is posted as `spawn_failed: <detail>` and read by coord's re-drive
/// classifier, so it is pinned to a LITERAL.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the default-location check reads the real login Keychain on macOS"
)]
fn the_refusal_detail_is_byte_identical_and_names_the_instance() {
    let fx = arrange();
    assert_eq!(
        spawn_account_refusal(None).as_deref(),
        Some("no authenticated Claude account on this runner — run /login (instance=primary)")
    );
    std::env::set_var("QONTINUI_INSTANCE_NAME", "test-9877");
    assert_eq!(
        spawn_account_refusal(None).as_deref(),
        Some("no authenticated Claude account on this runner — run /login (instance=test-9877)")
    );
    assert_eq!(
        spawn_account_refusal(Some("/a/resolved/dir")),
        None,
        "a resolved dir is the seam's own validated account"
    );
    point_default_location_at(&fx.live_default.1);
    assert_eq!(
        spawn_account_refusal(None),
        None,
        "an unset CLAUDE_CONFIG_DIR is safe over a live default login"
    );
}

/// The four agent spawn seams (terminal continuation, condition check, headless
/// `claude`, looping agent) refuse through the helper and keep no copy of the
/// detail to drift. `claude_session/runner.rs` is the deliberate exception: its
/// own text adds the non-retryable marker and the config-dir source, and no gate
/// continuation reaches it.
#[test]
fn the_four_agent_spawn_seams_refuse_through_the_one_helper() {
    const DETAIL: &str = "no authenticated Claude account on this runner — run /login";
    const CALL: &str = "crate::ai_provider::spawn_account_refusal(";
    assert_eq!(include_str!("config.rs").matches(DETAIL).count(), 1);
    for (file, source, seams) in [
        ("agent_runtime.rs", include_str!("../agent_runtime.rs"), 3),
        (
            "looping_agent_supervisor.rs",
            include_str!("../looping_agent_supervisor.rs"),
            1,
        ),
    ] {
        assert_eq!(source.matches(DETAIL).count(), 0, "{file}");
        assert_eq!(source.matches(CALL).count(), seams, "{file}");
    }
}
