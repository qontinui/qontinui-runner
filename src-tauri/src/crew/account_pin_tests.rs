//! The account pin, from the frame to the child's environment.
#![cfg(test)]

use super::*;

use crate::ai_provider::config::test_support::dir_with_live_credentials;
use crate::ai_provider::config::ResolvedConfigDirRestore;
use crate::ai_provider::{set_resolved_config_dir, ClaudeConfigDirSource};
use crate::settings::AccountSelectionMode;

const AGENT_RUNTIME: &str = include_str!("../agent_runtime.rs");

/// The body of the fn declared by `signature` in agent_runtime.rs.
fn fn_body<'a>(src: &'a str, signature: &str) -> &'a str {
    assert_eq!(src.matches(signature).count(), 1, "{signature} is unique");
    let (_, rest) = src.split_once(signature).expect("the fn exists");
    rest.split_once("\n}\n").expect("the fn ends").0
}

/// Which arms launch their child under the frame's pin: (terminal, headless).
/// Each needs both halves: the dispatch hands the arm the resolved pin, and the
/// arm resolves its child's account from it.
/// A needle that is itself a spawn or allocating call is spelled in pieces, so
/// the source scans of those calls do not read this file as a call site.
fn arms_honouring_the_pin(src: &str) -> (bool, bool) {
    let squeeze = |s: &str| s.split_whitespace().collect::<String>();
    let dispatch = squeeze(fn_body(src, "async fn run_gate_continuation_inner("));
    let resolves = dispatch.contains("crew::account_pin::resolve_frame_pin(");
    let call = |name: &str| {
        dispatch
            .split_once(name)
            .and_then(|(_, rest)| rest.split_once(").await"))
            .map(|(args, _)| args.to_string())
            .unwrap_or_default()
    };
    let terminal = squeeze(fn_body(src, "async fn run_continuation_terminal("));
    let headless = squeeze(fn_body(src, "async fn run_continuation_headless("));
    (
        resolves
            && call("run_continuation_terminal(").contains(",account_pin,")
            && terminal.contains("}=resolve_account_for_spawn(account_pin).await;"),
        resolves
            && call("run_continuation_headless(").contains(",account_pin.as_ref(),")
            && headless.contains(concat!(
                "spawn_claude_child",
                "(workdir,initial_prompt,account_pin,"
            )),
    )
}

fn resolved(dir: &str) -> ResolvedAccount {
    ResolvedAccount {
        config_dir: dir.to_string(),
        account_name: "pinned".to_string(),
        cooldown_remaining_secs: None,
    }
}

/// A frame's pin, read off the wire and resolved with its hash checked.
fn pin_from_frame(dir: &str) -> AccountChoice {
    let payload: crate::agent_runtime::GateContinuationPayload =
        serde_json::from_value(serde_json::json!({
            "target_device_id": uuid::Uuid::new_v4(),
            "initial_prompt": "p",
            "source": "gate_continuation",
            "account": ".claude-pinned",
            "account_hash": "ABC123",
        }))
        .expect("a pinned continuation frame");
    let account = resolve_pin_with(
        payload.account.as_deref(),
        payload.account_hash.as_deref(),
        |label| {
            assert_eq!(label, ".claude-pinned");
            Ok(resolved(dir))
        },
        |asked| (asked == dir).then(|| "abc123".to_string()),
    )
    .expect("the pin resolves")
    .expect("the frame names an account");
    AccountChoice::Pinned(account.config_dir)
}

/// The terminal arm's account is the pin, whatever a sibling spawn picks in the
/// meantime: it takes no pick and never reads the shared resolved dir. The arm
/// itself needs a live app window, so its wiring to that resolution, once and
/// ahead of the start attempts, is read from its source.
#[tokio::test(flavor = "multi_thread")]
async fn pinned_continuation_launches_under_pinned_dir_while_another_spawn_picks() {
    let _amb = crate::test_env::isolated_ambient();
    let _fleet = crate::mcp::fleet_policy_poller::pin_account_selection_for_test(Some(
        AccountSelectionMode::WeightedRandom,
    ));
    let (_pinned_guard, pinned) = dir_with_live_credentials();
    let (_sibling_guard, sibling) = dir_with_live_credentials();
    let _restore = ResolvedConfigDirRestore::capture();

    let pin = pin_from_frame(&pinned);
    let drawn = sibling.clone();
    let another = crate::agent_runtime::resolve_account_for_spawn_with(None, move || {
        set_resolved_config_dir(Some(drawn.clone()));
        Some(drawn)
    })
    .await;
    assert_eq!(another.dir.as_deref(), Some(sibling.as_str()));

    let picked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let picked_in_pick = picked.clone();
    let own = crate::agent_runtime::resolve_account_for_spawn_with(Some(pin), move || {
        picked_in_pick.store(true, std::sync::atomic::Ordering::SeqCst);
        None
    })
    .await;
    assert_eq!(own.dir.as_deref(), Some(pinned.as_str()));
    assert_eq!(own.source, ClaudeConfigDirSource::RequestOverride);
    assert!(!picked.load(std::sync::atomic::Ordering::SeqCst));

    let arm = fn_body(AGENT_RUNTIME, "async fn run_continuation_terminal(");
    assert_eq!(arm.matches("resolve_account_for_spawn(").count(), 1);
    let resolved_at = arm
        .find("} = resolve_account_for_spawn(account_pin).await;")
        .expect("the arm resolves its account from the pin");
    let hint = arm
        .find("config_dir: selected_config_dir.clone(),")
        .expect("that account is what the pane is created under");
    assert!(resolved_at < hint);
    assert!(arms_honouring_the_pin(AGENT_RUNTIME).0);
}

/// The token is on the heartbeat exactly when both arms honour the pin.
#[test]
fn frame_account_pin_advertised_only_with_per_child_dir() {
    let advertised = frame_capabilities_given(false);
    let advertises = advertised.iter().any(|c| c == "frame:account-pin");
    let (terminal, headless) = arms_honouring_the_pin(AGENT_RUNTIME);
    assert_eq!(
        advertises,
        terminal && headless,
        "terminal={terminal} headless={headless}"
    );
    assert!(advertises);

    // The reader can say no, for each half of each arm.
    let without = |from: &str, to: &str| {
        assert!(AGENT_RUNTIME.contains(from), "{from}");
        arms_honouring_the_pin(&AGENT_RUNTIME.replace(from, to))
    };
    assert_eq!(
        without(
            "resolve_account_for_spawn(account_pin)",
            "resolve_account_for_spawn(None)"
        ),
        (false, true)
    );
    assert_eq!(
        without(
            "        initial_prompt,\n        account_pin,\n",
            "        initial_prompt,\n        None,\n"
        ),
        (true, false)
    );
    assert_eq!(without("account_pin.as_ref(),\n", "None,\n"), (true, false));
    assert_eq!(
        without(
            "no_worktree_cause.as_deref(),\n                account_pin,\n",
            "no_worktree_cause.as_deref(),\n                None,\n"
        ),
        (false, true)
    );

    let heartbeat = include_str!("../fleet.rs")
        .split_once("pub async fn heartbeat_to_coord(")
        .and_then(|(_, rest)| rest.split_once("\n}\n"))
        .expect("the heartbeat")
        .0;
    let heartbeat: String = heartbeat.split_whitespace().collect();
    assert!(heartbeat.contains(
        "capabilities.extend(spawn_blocking_tracked(crate::crew::account_pin::frame_capabilities)"
    ));
}

/// A pin this device cannot honour is a typed refusal, posted against the
/// claimed gate, and nothing is created for it.
#[tokio::test(flavor = "multi_thread")]
async fn not_in_roster_reports_typed_outcome() {
    let _amb = crate::test_env::isolated_ambient();

    // The live roster has no such account.
    let refusal = resolve_frame_pin(Some(".claude-nobody-has-this"), Some("abc"))
        .await
        .expect_err("an account off the roster is refused");
    assert_eq!(refusal.detail(), "account_pin_refused: not_in_roster");

    // Posted as the gate's spawn outcome.
    let posts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = posts.clone();
    let app = axum::Router::new().fallback(
        move |uri: axum::http::Uri, axum::Json(body): axum::Json<serde_json::Value>| {
            sink.lock().unwrap().push((uri.path().to_string(), body));
            async { axum::Json(serde_json::json!({})) }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::env::set_var(
        "COORD_HTTP_URL",
        format!("http://{}", listener.local_addr().unwrap()),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    let gate = uuid::Uuid::new_v4();
    let err = crate::agent_runtime::refuse_account_pin(
        Some(gate),
        uuid::Uuid::new_v4(),
        None,
        false,
        &refusal,
    )
    .await;
    assert_eq!(err.to_string(), "account_pin_refused: not_in_roster");
    let posts = posts.lock().unwrap().clone();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(posts[0].0.contains(&gate.to_string()), "{posts:?}");
    assert_eq!(posts[0].1["outcome"], "spawn_failed");
    assert_eq!(posts[0].1["detail"], "account_pin_refused: not_in_roster");

    // Resolved before the claim; refused after it, and before any worktree.
    let dispatch = fn_body(AGENT_RUNTIME, "async fn run_gate_continuation_inner(");
    let at = |needle: &str| {
        dispatch
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} in the dispatch"))
    };
    let order = [
        at("crew::account_pin::resolve_frame_pin("),
        at("match claim_if_spawn_ready("),
        at("return Err(refuse_account_pin("),
        at(concat!("match acquire_continuation_workdir", "(")),
        at("run_continuation_terminal("),
        at("run_continuation_headless("),
    ];
    assert!(order.is_sorted(), "{order:?}");
}

/// A declared model gateway decides every child's config dir, so this device
/// neither offers the pin nor accepts one that arrives anyway.
#[test]
fn a_declared_gateway_withdraws_and_refuses_the_pin() {
    assert!(frame_capabilities_given(true).is_empty());
    assert_eq!(refuse_under_gateway(false), Ok(()));
    assert_eq!(
        refuse_under_gateway(true).unwrap_err().detail(),
        "account_pin_refused: no_credentials"
    );
    let source = include_str!("account_pin.rs");
    let resolver = fn_body(source, "pub(crate) async fn resolve_frame_pin(");
    let gateway = resolver
        .find("refuse_under_gateway(crate::model_gateway::gateway_declared())?;")
        .expect("the live resolver asks about the gateway");
    assert!(gateway < resolver.find("resolve_pin_with(").expect("the lookup"));
}

#[test]
fn every_refusal_is_typed_and_no_pin_is_no_refusal() {
    let reason = |account: Option<&str>,
                  hash: Option<&str>,
                  answer: Result<ResolvedAccount, AccountSelectError>,
                  actual: Option<&str>| {
        resolve_pin_with(account, hash, |_| answer, |_| actual.map(str::to_string))
            .map(|r| r.is_some())
            .map_err(|r| r.detail())
    };
    let ok = || Ok(resolved("/a"));
    let refused = |why: &str| Err(format!("account_pin_refused: {why}"));
    let off_roster = AccountSelectError::NotInRoster {
        requested: "x".into(),
        roster: vec![],
    };
    let logged_out = AccountSelectError::NotLoggedIn {
        config_dir: "/a".into(),
    };
    assert_eq!(
        reason(Some("x"), None, Err(off_roster), None),
        refused("not_in_roster")
    );
    assert_eq!(
        reason(Some("x"), Some("h"), Err(logged_out), Some("h")),
        refused("no_credentials")
    );
    assert_eq!(
        reason(Some("x"), Some("h"), ok(), Some("other")),
        refused("hash_mismatch")
    );
    // An identity that cannot be read is not a match.
    assert_eq!(
        reason(Some("x"), Some("h"), ok(), None),
        refused("hash_mismatch")
    );
    assert_eq!(
        reason(None, Some("h"), ok(), Some("h")),
        refused("not_in_roster")
    );
    assert_eq!(reason(Some("x"), Some("h"), ok(), Some("H")), Ok(true));
    assert_eq!(reason(Some("x"), None, ok(), None), Ok(true));
    assert_eq!(reason(None, None, ok(), None), Ok(false));
}

/// An unreadable pin never fails the frame and never reads as "no pin".
#[test]
fn an_unreadable_pin_key_is_kept_to_be_refused() {
    #[derive(serde::Deserialize)]
    struct Frame {
        #[serde(default, deserialize_with = "deserialize_pin_key")]
        account: Option<String>,
    }
    let read = |v: serde_json::Value| serde_json::from_value::<Frame>(v).unwrap().account;
    assert_eq!(read(serde_json::json!({})), None);
    assert_eq!(read(serde_json::json!({"account": null})), None);
    assert_eq!(
        read(serde_json::json!({"account": "a"})).as_deref(),
        Some("a")
    );
    assert_eq!(
        read(serde_json::json!({"account": {"label": "a"}})).as_deref(),
        Some(r#"{"label":"a"}"#)
    );
}

/// A fake `claude` that writes the `CLAUDE_CONFIG_DIR` it was started with.
fn fake_claude(dir: &std::path::Path) -> (String, std::path::PathBuf) {
    let out = dir.join("config-dir.txt");
    let (name, script) = if cfg!(windows) {
        (
            "fake-claude.cmd",
            "@echo off\r\n>\"%~dp0config-dir.txt\" echo %CLAUDE_CONFIG_DIR%\r\nfindstr \"^\" >nul\r\nexit /b 0\r\n",
        )
    } else {
        (
            "fake-claude",
            "#!/bin/sh\nprintf '%s\\n' \"$CLAUDE_CONFIG_DIR\" > \"$(dirname \"$0\")/config-dir.txt\"\ncat > /dev/null\n",
        )
    };
    let path = dir.join(name);
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (path.to_string_lossy().into_owned(), out)
}

/// The headless arm's real child runs under the pinned account's config dir
/// while the shared resolved dir names a sibling's pick.
#[tokio::test(flavor = "multi_thread")]
async fn headless_continuation_launches_under_pinned_dir() {
    let _amb = crate::test_env::isolated_ambient();
    let _env = crate::test_env::EnvVarRestore::capture(&["QONTINUI_TRUST_GATE_TIER"]);
    // The scratch cwd is no trusted or coord-allocated tree.
    std::env::set_var("QONTINUI_TRUST_GATE_TIER", "proceed");
    let _fleet = crate::mcp::fleet_policy_poller::pin_account_selection_for_test(Some(
        AccountSelectionMode::WeightedRandom,
    ));
    let (_pinned_guard, pinned) = dir_with_live_credentials();
    let (_sibling_guard, sibling) = dir_with_live_credentials();
    let _restore = ResolvedConfigDirRestore::capture();
    set_resolved_config_dir(Some(sibling));

    let bin_dir = tempfile::tempdir().unwrap();
    let (bin, out) = fake_claude(bin_dir.path());
    let cwd = tempfile::tempdir().unwrap();
    let pin = pin_from_frame(&pinned);
    let clean = crate::agent_runtime::run_headless_continuation_for_test(
        &cwd.path().to_string_lossy(),
        &bin,
        Some(&pin),
    )
    .await
    .expect("the fake claude runs");
    assert!(clean, "the child exits cleanly");
    assert_eq!(
        std::fs::read_to_string(&out)
            .expect("the child recorded its config dir")
            .trim(),
        pinned
    );
}
