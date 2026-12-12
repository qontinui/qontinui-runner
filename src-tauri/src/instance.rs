//! Runner instance identity helpers.
//!
//! The supervisor sets `QONTINUI_INSTANCE_NAME` when spawning non-primary
//! runners (test runners, themed runners, etc.). This module centralizes the
//! detection and provides a path-segment helper so per-runner on-disk state
//! can be isolated without touching shared state (settings.json,
//! auth_tokens.enc, PostgreSQL).
//!
//! Primary runner: `data_subdir()` returns `None` — existing paths unchanged.
//! Secondary:      `data_subdir()` returns `Some("instance-<sanitized>")`.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use tracing::{debug, error, info};

/// The env-identity primitives live in the LIB crate
/// ([`qontinui_runner_lib::instance_env`]) so the `qontinui_profile` bin —
/// which cannot import from the runner bin's module tree — shares the SAME
/// primary/secondary predicate the settings/tier persist guards use. Re-exported
/// here so every `crate::instance::{instance_name, is_secondary}` call site in
/// this bin keeps resolving, against exactly one implementation.
///
/// The rest of this module stays bin-side: it reaches into `crate::mcp::types`
/// and `crate::session`, neither of which is in the lib.
pub use qontinui_runner_lib::instance_env::{
    instance_name, instance_root, is_secondary, shares_primary_settings,
};

/// True iff this runner is the canonical instance — the one allowed to own
/// SHARED, machine-wide state that is not path-isolated per instance.
///
/// The umbrella-root `.mcp.json` (`D:/qontinui-root/.mcp.json`) is exactly that
/// kind of state: every Claude session opened at the workspace root reads it,
/// and it is the sole path to coord-mcp (and therefore to the policy system) for
/// those sessions. A secondary that writes its own ephemeral port + nonce there
/// and then exits leaves the file naming a corpse, with nothing to heal it until
/// the primary next boots — which, for a protected primary, can be days.
///
/// **Deliberately `resolve_data_subdir`-based, not [`is_secondary`].**
/// `is_secondary()` keys on `QONTINUI_INSTANCE_NAME` and `QONTINUI_INSTANCE_ROOT`
/// only, so a secondary the supervisor spawned with neither reads as PRIMARY and
/// would be handed
/// the shared root config — the exact fail-open this guard exists to prevent.
/// `resolve_data_subdir` additionally detects a secondary by `primary_port` or
/// a non-default API port, so a nameless secondary fails CLOSED (quarantined,
/// hence `false` here). Same isolation boundary [`scope_path`] already enforces
/// for on-disk state, applied to the one shared file it never covered.
///
/// Unlike [`data_subdir`] this does NOT emit the nameless-secondary `error!` —
/// it is consulted on write-decision paths that can run many times per session,
/// and `data_subdir` already logs that supervisor bug loudly on the boot path.
pub fn owns_shared_root_state() -> bool {
    data_subdir_quiet().is_none()
}

/// [`data_subdir`] WITHOUT the nameless-secondary `error!`: the same token,
/// for callers that run per event (a pressure stop names its instance with it)
/// and would otherwise re-log that supervisor bug on every call. The boot path
/// still calls [`data_subdir`], so the bug is logged loudly once.
pub fn data_subdir_quiet() -> Option<String> {
    resolve_data_subdir(
        instance_name().as_deref(),
        instance_root().as_deref(),
        primary_port(),
        crate::mcp::types::get_mcp_api_port(),
    )
}

/// Classify this runner from the env it was launched with.
///
/// Asymmetry note: `QONTINUI_INSTANCE_NAME` is set for both temp and named
/// runners by the supervisor, so the runner alone cannot distinguish them.
/// This helper returns `RunnerKind::Named { name }` for any secondary; the
/// supervisor uses `RunnerKind::from_id` (with the runner id, not env) to
/// produce the precise variant. Callers in the runner that need the
/// secondary/primary split should still prefer `is_secondary()` for clarity.
///
/// A nameless runner under an instance root is `Named` with its stable
/// `rooted_instance_id` — never `Primary`, which would hand it the primary's
/// WebView2 profile fallback in [`webview2_data_dir`].
pub fn runner_kind() -> qontinui_types::wire::runner_kind::RunnerKind {
    runner_kind_from(instance_name(), instance_root().as_deref())
}

/// Env-free core of [`runner_kind`].
fn runner_kind_from(
    name: Option<String>,
    instance_root: Option<&Path>,
) -> qontinui_types::wire::runner_kind::RunnerKind {
    use qontinui_types::wire::runner_kind::RunnerKind;
    match (name, instance_root) {
        (Some(name), _) => RunnerKind::Named { name },
        (None, Some(root)) => RunnerKind::Named {
            name: qontinui_runner_lib::instance_env::rooted_instance_id(root),
        },
        (None, None) => RunnerKind::Primary,
    }
}

/// Pure decision core for [`data_subdir`] — every input injected, so it is
/// testable without touching process-global env (which races the parallel test
/// harness; `scheduler_service`'s tests mutate `QONTINUI_PORT` concurrently).
///
/// - `name`: `QONTINUI_INSTANCE_NAME`, the supervisor's explicit instance id.
/// - `instance_root`: `QONTINUI_INSTANCE_ROOT` — a SUBJECT runner's root (plan
///   `2026-10-04-a-subject-runner-must-be-fully-isolated-from-the-harness-runner`
///   D3). A root implies secondary; a named subject keeps its name's subdir,
///   a nameless one gets the stable [`rooted_subdir`] of its root.
/// - `primary_port`: `QONTINUI_PRIMARY_PORT` — set only on a runner that has a
///   primary to proxy to, i.e. never on the primary itself.
/// - `api_port`: this runner's API port. Only the primary owns
///   [`crate::mcp::types::MCP_API_PORT`].
///
/// Returns `None` — the unscoped, primary-owned path — ONLY for a runner that
/// presents no secondary signal at all.
pub(crate) fn resolve_data_subdir(
    name: Option<&str>,
    instance_root: Option<&Path>,
    primary_port: Option<u16>,
    api_port: u16,
) -> Option<String> {
    if let Some(n) = name {
        return Some(format!("instance-{}", sanitize(n)));
    }
    if let Some(root) = instance_root {
        return Some(rooted_subdir(root));
    }
    if primary_port.is_some() || api_port != crate::mcp::types::MCP_API_PORT {
        // Secondary by another signal, but nameless — quarantine, never the
        // primary's path.
        return Some(format!("instance-unnamed-{api_port}"));
    }
    None
}

/// The data subdir of a NAMELESS subject: `instance-<rooted_instance_id>`, i.e.
/// `instance-root-<16 hex>`. Stable across processes, releases and spellings
/// of the same root, so a subject restarted under it finds its own scoped
/// state again, and two subjects under different roots never share a subdir of
/// a still machine-global base.
fn rooted_subdir(root: &Path) -> String {
    format!(
        "instance-{}",
        qontinui_runner_lib::instance_env::rooted_instance_id(root)
    )
}

/// Returns the per-instance path segment, or `None` for the primary runner.
///
/// Primary:   `None`                            → callers leave paths alone
/// Secondary: `Some("instance-<sanitized>")`    → callers append to per-runner dirs
///
/// Fails CLOSED (see [`scope_path`]): a runner that is a secondary by any other
/// signal but carries no instance name is quarantined under
/// `instance-unnamed-<port>` rather than being handed the primary's `None`.
pub fn data_subdir() -> Option<String> {
    let name = instance_name();
    let root = instance_root();
    let primary = primary_port();
    let api_port = crate::mcp::types::get_mcp_api_port();
    let sub = resolve_data_subdir(name.as_deref(), root.as_deref(), primary, api_port);

    // A nameless SUBJECT (instance root set) is not a supervisor slip — the
    // root is its identity — so only a rootless nameless secondary is loud.
    if name.is_none() && root.is_none() && sub.is_some() {
        // Loud, not silent: this is a supervisor bug (it is contracted to set
        // QONTINUI_INSTANCE_NAME on every non-primary spawn) and the operator
        // needs to see it — but the runner still gets a usable, ISOLATED path.
        error!(
            port = api_port,
            primary_port = ?primary,
            subdir = ?sub,
            "instance: this runner is a SECONDARY (primary port set, or a non-default API port) \
             but QONTINUI_INSTANCE_NAME is unset — refusing primary-scoped state and quarantining \
             under an unnamed-instance dir. The supervisor must set QONTINUI_INSTANCE_NAME."
        );
    }
    sub
}

/// Append the instance subdir to `base` when this runner is a secondary.
/// Returns `base` unchanged for the primary runner.
///
/// **Fail-closed on the isolation boundary.** This used to key on
/// `QONTINUI_INSTANCE_NAME` alone, so a secondary launched without that env var
/// silently resolved to the PRIMARY's paths and could clobber the operator's
/// live pane layout / session outbox — the whole isolation depended on the
/// supervisor never forgetting the env, with no runner-side assertion. A
/// secondary detected by any other signal now gets a quarantined
/// `instance-unnamed-<port>` dir plus an `error!`, never the primary's.
///
/// Why quarantine rather than abort: the property that matters is "never open
/// primary-scoped state", and every caller here (logs, prompts, configs, the
/// pane store) is on the boot path — aborting would turn a supervisor env slip
/// into a dead runner, while quarantining keeps it working in isolation. The
/// primary itself (default port, no primary to proxy to) is untouched.
///
/// **Under an instance root** a base the seam already placed INSIDE the root
/// (`instance_env::platform_dir`, plan
/// `2026-10-04-a-subject-runner-must-be-fully-isolated-from-the-harness-runner`
/// D1) is returned unchanged: the root is the subject's whole namespace, so a
/// further `instance-<id>` level would only rename its own state. A base
/// outside the root still gets the subdir — defence in depth for a site that
/// was never routed through the seam.
pub fn scope_path(base: &Path) -> PathBuf {
    scope_path_for(base, instance_root().as_deref(), data_subdir)
}

/// Env-free core of [`scope_path`]; `subdir` is consulted only when the base
/// is not already inside `instance_root`.
pub(crate) fn scope_path_for(
    base: &Path,
    instance_root: Option<&Path>,
    subdir: impl FnOnce() -> Option<String>,
) -> PathBuf {
    if instance_root.is_some_and(|root| base.starts_with(root)) {
        return base.to_path_buf();
    }
    match subdir() {
        Some(sub) => base.join(sub),
        None => base.to_path_buf(),
    }
}

/// The primary runner's port, if this is a secondary instance.
pub fn primary_port() -> Option<u16> {
    std::env::var("QONTINUI_PRIMARY_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
}

// ============================================================================
// Subject-runner instance root (plan
// `2026-10-04-a-subject-runner-must-be-fully-isolated-from-the-harness-runner`)
// ============================================================================
//
// The contract itself — validation, root-derived defaults, the refusal — lives
// in the LIB (`qontinui_runner_lib::instance_env`) so every binary of this
// crate runs the same one first thing in its `main`. Only the runner bin binds
// `QONTINUI_PORT`, so only it requires one.

/// The runner bin's startup contract: [`qontinui_runner_lib::instance_env::enforce_instance_root_or_exit`]
/// with the port required (D3). A no-op without an instance root.
pub fn enforce_instance_root_at_startup() {
    qontinui_runner_lib::instance_env::enforce_instance_root_or_exit(true);
}

/// The ports the MCP API bind loop tries, in order. Normally `port` and two
/// fallbacks (a crashed predecessor's zombie sockets on Windows). Under an
/// instance root ONLY `port`: the launcher chose it and is about to address
/// the subject on it, and a silent `+1` could land on another runner's port.
pub fn api_ports_to_try(port: u16) -> Vec<u16> {
    api_ports_to_try_for(port, instance_root().is_some())
}

/// Test support: turn an [`crate::test_env::IsolatedAmbient`] into a NAMELESS
/// subject launch — a root at `<fixture>/subject` and the root-confined keys
/// the fixture points at its own dir cleared (`root_confined_keys_set_to_dir`;
/// the fixture has already removed the instance identity and every other
/// root-confined key, and restores them all), then the real lib startup contract
/// (`apply_instance_root_env`, CLI form) applied, exactly as a binary's `main`
/// would. Returns the root.
#[cfg(test)]
pub(crate) fn enter_rooted_subject_for_test(amb: &crate::test_env::IsolatedAmbient) -> PathBuf {
    for key in crate::test_env::root_confined_keys_set_to_dir() {
        std::env::remove_var(key);
    }
    let root = amb.dir().join("subject");
    std::env::set_var("QONTINUI_INSTANCE_ROOT", &root);
    let applied = qontinui_runner_lib::instance_env::apply_instance_root_env(false)
        .expect("the fixture's subject launch must satisfy the contract");
    assert_eq!(applied.as_deref(), Some(root.as_path()));
    root
}

/// Env-free core of [`api_ports_to_try`].
fn api_ports_to_try_for(port: u16, under_instance_root: bool) -> Vec<u16> {
    if under_instance_root {
        vec![port]
    } else {
        vec![port, port + 1, port + 2]
    }
}

/// Resolve the WebView2 user-data folder for this runner.
///
/// Resolution order:
///
/// 1. `WEBVIEW2_USER_DATA_FOLDER` env var (set by qontinui-supervisor on the
///    spawn command). This is the supervisor-blessed canonical path.
/// 2. Fallback: derive from `RunnerKind` using
///    `qontinui_types::wire::webview2::webview2_data_dir`. This kicks in
///    when the runner is launched standalone (no supervisor) — typically
///    only the primary, but secondaries launched manually for debugging
///    work too.
///
/// Windows-only — returns `None` on every other platform (the env var is
/// also unused off-Windows; non-Windows webview backends ignore it).
///
/// The fallback uses `instance_name()` as the runner-id substitute because
/// the runner doesn't otherwise know its supervisor-assigned id. For named
/// secondaries that matches the on-disk folder layout exactly (the
/// supervisor's id for a named runner is `named-{port}-{uuid}`, which
/// equals the `QONTINUI_INSTANCE_NAME` env value). For temp runners
/// launched without a supervisor (an unusual case) we fall back to
/// `"primary"` because the runner has no id to differentiate itself —
/// callers should rely on the env var path in supervised setups.
#[cfg(target_os = "windows")]
pub fn webview2_data_dir() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var("WEBVIEW2_USER_DATA_FOLDER")
        .ok()
        .filter(|s| !s.is_empty())
    {
        return Some(std::path::PathBuf::from(p));
    }
    let kind = runner_kind();
    // The kind's own name: the instance name, or a root-only subject's
    // `rooted_instance_id` — never "primary" for anything but the primary.
    let id = match &kind {
        qontinui_types::wire::runner_kind::RunnerKind::Named { name } => name.clone(),
        _ => instance_name().unwrap_or_else(|| "primary".into()),
    };
    qontinui_types::wire::webview2_data_dir(&kind, &id)
}

/// Off Windows: `None` (the webview backend's own default) for every runner
/// EXCEPT a subject under an instance root, which gets its root's webview dir —
/// `WEBVIEW2_USER_DATA_FOLDER`, which startup always exports inside the root,
/// else `<root>/webview`. Applied through the same `data_directory` path as
/// Windows (`webview_recovery`), so on Linux WebKitGTK's cookies /
/// localStorage are the subject's own too. macOS's WKWebView ignores
/// `data_directory`, so a subject there still shares the harness's web store
/// (plan
/// `2026-10-04-a-subject-runner-must-be-fully-isolated-from-the-harness-runner`
/// D1).
#[cfg(not(target_os = "windows"))]
pub fn webview2_data_dir() -> Option<std::path::PathBuf> {
    let root = instance_root()?;
    Some(
        std::env::var("WEBVIEW2_USER_DATA_FOLDER")
            .ok()
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                root.join(qontinui_runner_lib::instance_env::INSTANCE_ROOT_WEBVIEW_SUBDIR)
            }),
    )
}

/// Register this secondary instance with the primary runner.
///
/// Called on startup when `QONTINUI_PRIMARY_PORT` is set. Best-effort:
/// failure is non-fatal (the runner works standalone). Returns the
/// registration ID on success.
pub async fn register_with_primary() -> Option<String> {
    let primary = primary_port()?;
    let own_name = instance_name()?;
    let own_port = crate::mcp::types::get_mcp_api_port();

    info!(
        "Registering with primary runner on port {} (name={}, port={})",
        primary, own_name, own_port
    );

    let client = qontinui_runner_lib::outbound_net::client_builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .ok()?;

    let url = format!("http://127.0.0.1:{}/instances/register", primary);
    let body = serde_json::json!({
        "name": own_name,
        "port": own_port,
        "pid": std::process::id(),
    });

    match client.post(&url).json(&body).send().await {
        Ok(resp) if resp.status().is_success() => {
            let data: serde_json::Value = resp.json().await.ok()?;
            let id = data
                .get("data")
                .and_then(|d| d.get("id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            info!("Registered with primary (id={:?})", id);
            id
        }
        Ok(resp) => {
            debug!("Registration with primary failed: HTTP {}", resp.status());
            None
        }
        Err(e) => {
            debug!("Registration with primary failed: {}", e);
            None
        }
    }
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_path_leaves_a_base_inside_the_instance_root_alone() {
        let root = std::env::temp_dir().join("scope-subject-root");
        let inside = root.join("data").join("config").join("com.qontinui.runner");
        let outside = std::env::temp_dir()
            .join("machine-config")
            .join("com.qontinui.runner");
        let sub = || Some("instance-root-0123456789abcdef".to_string());
        assert_eq!(
            scope_path_for(&inside, Some(&root), || panic!(
                "not consulted inside the root"
            )),
            inside
        );
        assert_eq!(
            scope_path_for(&outside, Some(&root), sub),
            outside.join("instance-root-0123456789abcdef"),
            "a base outside the root is still scoped"
        );
        assert_eq!(
            scope_path_for(&outside, None, || None),
            outside,
            "the primary"
        );
        assert_eq!(
            scope_path_for(&outside, None, || Some("instance-x".into())),
            outside.join("instance-x")
        );
    }

    #[test]
    fn sanitize_keeps_safe_chars() {
        assert_eq!(sanitize("test-runner_1"), "test-runner_1");
        assert_eq!(sanitize("abc/def"), "abc_def");
        assert_eq!(sanitize("weird name!"), "weird_name_");
    }

    /// The outbox base dir (`~/.qontinui/runner`) must scope per-instance for
    /// secondaries so spawn-test runners never race the primary on a single
    /// shared `session-outbox.jsonl`. This asserts the exact `scope_path`
    /// contract relied on by the outbox + pane-store wiring in `main.rs`.
    ///
    /// The fixture captures `QONTINUI_INSTANCE_NAME` and restores it on drop,
    /// unwinding included, so a failed assertion cannot leave every later test
    /// in the binary reading a secondary. It also removes the hosting runner's
    /// instance family first, so an inherited `QONTINUI_INSTANCE_ROOT` cannot
    /// short-circuit `scope_path`.
    #[test]
    fn scope_path_isolates_outbox_dir_for_secondary() {
        let _amb = crate::test_env::isolated_ambient();
        let base = Path::new(".qontinui").join("runner");

        // Secondary: appends `instance-<sanitized-name>`.
        std::env::set_var("QONTINUI_INSTANCE_NAME", "test-runner 7!");
        let scoped = scope_path(&base);
        assert_eq!(
            scoped,
            base.join("instance-test-runner_7_"),
            "secondary outbox dir must be instance-scoped"
        );
        let outbox = scoped.join("session-outbox.jsonl");
        assert!(outbox.to_string_lossy().contains("instance-test-runner_7_"));
    }

    const PRIMARY: u16 = crate::mcp::types::MCP_API_PORT;

    /// The PRIMARY runner (no `QONTINUI_INSTANCE_NAME`, default port, no
    /// primary to proxy to) must keep resolving to the UNSCOPED legacy path so
    /// its pre-existing pending outbox rows are never orphaned.
    ///
    /// Asserted on the pure core rather than through the env: the fail-closed
    /// check reads `QONTINUI_PORT`, which `scheduler_service`'s tests mutate on
    /// other harness threads — an env-based assertion here would flake.
    #[test]
    fn primary_keeps_the_unscoped_path() {
        assert_eq!(resolve_data_subdir(None, None, None, PRIMARY), None);
    }

    /// Item 1 residual (fail-open on the isolation boundary): the isolation
    /// used to key on `QONTINUI_INSTANCE_NAME` alone, so a secondary spawned
    /// without it silently resolved to the PRIMARY's paths and could clobber
    /// the operator's live pane layout. A secondary detected by ANY other
    /// signal must refuse primary-scoped state.
    #[test]
    fn nameless_secondary_refuses_primary_scoped_state() {
        // Non-default API port ⇒ not the primary.
        assert_eq!(
            resolve_data_subdir(None, None, None, 9877),
            Some("instance-unnamed-9877".to_string()),
        );
        // Has a primary to proxy to ⇒ not the primary, even on the default
        // port (the belt-and-braces signal).
        assert_eq!(
            resolve_data_subdir(None, None, Some(PRIMARY), PRIMARY),
            Some("instance-unnamed-9876".to_string()),
        );
        // The property that actually matters: never the primary's own path.
        let base = Path::new(".qontinui").join("runner");
        for sub in [
            resolve_data_subdir(None, None, None, 9877),
            resolve_data_subdir(None, None, Some(PRIMARY), PRIMARY),
        ] {
            let scoped = base.join(sub.expect("a nameless secondary must be quarantined"));
            assert_ne!(scoped, base, "must not resolve to the primary's path");
        }
    }

    /// Regression (empty-Terminal-page incident): `window-assignments` used to
    /// be namespaced by API PORT. Temp-runner ports (9877-9899) are RECYCLED
    /// across spawns, so a fresh temp runner inherited the stale
    /// `window-assignments-9877.json` of an unrelated month-old runner —
    /// including a pop-out window bound to page "default". The frontend then
    /// hid that page from the main window (a pop-out "owns" it), so the
    /// Terminal tab rendered ZERO panes despite dozens of live PTYs, with no
    /// console error. Instance names are unique per spawn; the port is not an
    /// instance identity. This pins the wiring contract `main.rs` relies on.
    #[test]
    fn window_assignments_path_cannot_be_inherited_across_instances() {
        let base = Path::new(".qontinui").join("runner");
        let path_for = |name: &str, port: u16| {
            base.join(resolve_data_subdir(Some(name), None, None, port).unwrap())
                .join("window-assignments.json")
        };

        // Two runners that reuse the SAME recycled port must not share a file.
        let first = path_for("test-19f6faa3bf8-0", 9877);
        let recycled = path_for("test-19f6fd50c26-2", 9877);
        assert_ne!(
            first, recycled,
            "a recycled port must not resurrect a prior runner's pop-out windows"
        );

        // And neither may ever resolve to the primary's own file.
        let primary = base.join("window-assignments.json");
        assert_ne!(first, primary);
        assert_ne!(recycled, primary);
        assert_eq!(
            resolve_data_subdir(None, None, None, PRIMARY),
            None,
            "the primary keeps the legacy unscoped window-assignments path"
        );
    }

    /// Sibling to `window_assignments_path_cannot_be_inherited_across_instances`
    /// for the terminal-session lifecycle store + snapshot history (plan
    /// `2026-07-20-runner-port-keyed-state-inheritance`). The store used to be
    /// namespaced by API PORT; recycled temp-runner ports (9877-9899) let a
    /// fresh runner inherit a prior occupant's `terminal-sessions-<port>.json`
    /// (observed: 164 stale Jul-13 records → 81 phantom open rows → 27 foreign
    /// `claude --resume`s). Instance names are unique per spawn and durable per
    /// named runner, so scoping by instance identity makes that inheritance
    /// impossible. Pins the wiring contract
    /// `session_lifecycle_store::{store_path, snapshot_history_path}` rely on:
    /// both compose `scope_path(runner_dir).join(<plain filename>)`, so this
    /// pure `resolve_data_subdir` assertion covers their path composition
    /// without touching process-global env (which races the parallel harness).
    #[test]
    fn lifecycle_store_and_snapshot_paths_cannot_be_inherited_across_instances() {
        let base = Path::new(".qontinui").join("runner");
        let store_for = |name: &str, port: u16| {
            base.join(resolve_data_subdir(Some(name), None, None, port).unwrap())
                .join("terminal-sessions.json")
        };
        let snapshot_for = |name: &str, port: u16| {
            base.join(resolve_data_subdir(Some(name), None, None, port).unwrap())
                .join("session-restore")
                .join("session-snapshots.jsonl")
        };

        // (a) Two runners reusing the SAME recycled port 9877 with distinct
        // instance names must resolve to distinct store + snapshot files — no
        // recycled-port inheritance.
        assert_ne!(
            store_for("test-19f6faa3bf8-0", 9877),
            store_for("test-19f6fd50c26-2", 9877),
            "a recycled port must not resurrect a prior runner's session records"
        );
        assert_ne!(
            snapshot_for("test-19f6faa3bf8-0", 9877),
            snapshot_for("test-19f6fd50c26-2", 9877),
            "a recycled port must not resurrect a prior runner's snapshot history"
        );

        // (b) Neither secondary may ever resolve to the PRIMARY's own files —
        // this is the property that stops a secondary reading the primary's
        // store (the pre-existing latent bug the plain-unscoped call sites had).
        let primary_store = base.join("terminal-sessions.json");
        let primary_snapshot = base.join("session-restore").join("session-snapshots.jsonl");
        assert_ne!(store_for("test-19f6faa3bf8-0", 9877), primary_store);
        assert_ne!(store_for("test-19f6fd50c26-2", 9877), primary_store);
        assert_ne!(snapshot_for("test-19f6faa3bf8-0", 9877), primary_snapshot);

        // (c) The primary keeps the legacy UNSCOPED lifecycle/snapshot path
        // (`data_subdir() == None` ⇒ `scope_path` returns the base unchanged),
        // so its crash-recovery reattach is byte-for-byte preserved.
        assert_eq!(resolve_data_subdir(None, None, None, PRIMARY), None);
    }

    /// Sibling to `lifecycle_store_and_snapshot_paths_cannot_be_inherited_across_instances`
    /// for the clean-vs-crash SHUTDOWN MARKER (plan
    /// `2026-08-10-temp-runner-session-restore-isolation`, mechanism 3). The
    /// marker was the one piece of restore state the 2026-07-20 instance-scoping
    /// never touched: it stayed keyed by API PORT (`last-shutdown.json` for
    /// 9876, `last-shutdown-<port>.json` otherwise). Temp-runner ports
    /// (9877-9899) are RECYCLED, so a fresh temp runner read the PRIOR
    /// occupant's marker — and that marker is not cosmetic: it feeds
    /// `shutdown_marker::boot_classification()`, whose `prior_marker_at` is
    /// `terminal_session_list_open`'s cohort anchor and whose `crash_recovery`
    /// becomes `boot_was_clean`. A foreign runner's "last moment of life"
    /// therefore decided which of THIS runner's records counted as restorable.
    ///
    /// Two arms, and only the second gates this change:
    /// (a) the pure path-composition contract, asserted through
    ///     `resolve_data_subdir`. **This arm passed before the change too** —
    ///     `resolve_data_subdir` was already instance-scoped on `origin/main`;
    ///     it never mentions `marker_path`. It is kept as a readable statement
    ///     of the composition the fix relies on, not as evidence.
    /// (b) that production's `marker_path()` actually routes through that
    ///     scoping. THIS is the real test. It sets only
    ///     `QONTINUI_INSTANCE_NAME`, which `resolve_data_subdir` answers on its
    ///     FIRST branch without consulting the port at all — the same env-safe
    ///     shape `scope_path_isolates_outbox_dir_for_secondary` already uses.
    ///
    /// Honest note on the plan's "must be RED first" gate: this test names the
    /// ZERO-ARG `marker_path()`, which does not exist on the base, so against
    /// pre-change code it is a COMPILE error — which that gate excludes. A
    /// signature-changing refactor cannot satisfy it literally. Arm (b) WAS
    /// confirmed behaviourally red against an intermediate build (both instance
    /// names resolved to the identical
    /// `~/.qontinui/runner/last-shutdown-9877.json`). The shape that would be
    /// genuinely red against the base is `marker_path(9877)` called twice under
    /// two different `QONTINUI_INSTANCE_NAME` values asserting distinct paths;
    /// it is not written that way here because the port parameter is gone.
    #[test]
    fn shutdown_marker_path_cannot_be_inherited_across_instances() {
        // (a) Pure composition: two runners reusing the SAME recycled port must
        // resolve to distinct markers, and the primary keeps the unscoped one.
        let base = Path::new(".qontinui").join("runner");
        let marker_for = |name: &str, port: u16| {
            base.join(resolve_data_subdir(Some(name), None, None, port).unwrap())
                .join("last-shutdown.json")
        };
        assert_ne!(
            marker_for("test-19f6faa3bf8-0", 9877),
            marker_for("test-19f6fd50c26-2", 9877),
            "a recycled port must not hand a fresh runner a prior occupant's boot classification"
        );
        let primary_marker = base.join("last-shutdown.json");
        assert_ne!(marker_for("test-19f6faa3bf8-0", 9877), primary_marker);
        assert_ne!(marker_for("test-19f6fd50c26-2", 9877), primary_marker);
        assert_eq!(
            resolve_data_subdir(None, None, None, PRIMARY),
            None,
            "the primary keeps the legacy UNSCOPED last-shutdown.json"
        );

        // (b) The production resolver honours it.
        let _amb = crate::test_env::isolated_ambient();
        let _restore = crate::test_env::EnvVarRestore::capture(&["QONTINUI_INSTANCE_NAME"]);
        use crate::session::shutdown_marker::marker_path;

        std::env::set_var("QONTINUI_INSTANCE_NAME", "test-19f6faa3bf8-0");
        let first = marker_path();
        std::env::set_var("QONTINUI_INSTANCE_NAME", "test-19f6fd50c26-2");
        let recycled = marker_path();

        assert_ne!(
            first, recycled,
            "marker_path must be keyed on the per-spawn instance identity, not the recycled port"
        );
        for (name, path) in [
            ("test-19f6faa3bf8-0", &first),
            ("test-19f6fd50c26-2", &recycled),
        ] {
            let shown = path.to_string_lossy().replace('\\', "/");
            assert!(
                shown.ends_with(&format!("instance-{name}/last-shutdown.json")),
                "expected an instance-scoped marker for {name}, got {shown}"
            );
        }
    }

    /// An explicit instance name always wins — the normal supervised path is
    /// unchanged by the fail-closed guard, on any port.
    #[test]
    fn instance_name_wins_over_the_fallback() {
        assert_eq!(
            resolve_data_subdir(Some("test-runner 7!"), None, Some(PRIMARY), 9877),
            Some("instance-test-runner_7_".to_string()),
        );
        assert_eq!(
            resolve_data_subdir(Some("test-9877"), None, None, PRIMARY),
            Some("instance-test-9877".to_string()),
        );
    }
    // ------------------------------------------------------------------
    // Subject-runner instance root (plan
    // `2026-10-04-a-subject-runner-must-be-fully-isolated-from-the-harness-runner`).
    // The contract's own tests live with it in `instance_env`.
    // ------------------------------------------------------------------

    fn abs(rel: &str) -> PathBuf {
        std::env::temp_dir().join(rel)
    }

    /// D3: a root alone makes the runner a secondary with its own subdir, so
    /// `owns_shared_root_state()` (which is `resolve_data_subdir(..).is_none()`)
    /// is false and `scope_path` never hands it the primary's path — even on
    /// the primary's port with no primary to proxy to.
    #[test]
    fn an_instance_root_alone_is_a_scoped_secondary() {
        let root = abs("subject-a");
        let sub = resolve_data_subdir(None, Some(&root), None, PRIMARY)
            .expect("a rooted runner must never resolve to the primary's unscoped path");
        assert!(sub.starts_with("instance-root-"), "{sub}");
        assert_eq!(
            sub,
            format!(
                "instance-{}",
                qontinui_runner_lib::instance_env::rooted_instance_id(&root)
            )
        );
        // Stable for one root, distinct across roots.
        assert_eq!(
            resolve_data_subdir(None, Some(&root), None, 9877),
            Some(sub.clone())
        );
        assert_ne!(
            resolve_data_subdir(None, Some(&abs("subject-b")), None, PRIMARY),
            Some(sub)
        );
        // An explicit name still wins under a root.
        assert_eq!(
            resolve_data_subdir(Some("subject 1"), Some(&root), None, 9877),
            Some("instance-subject_1".to_string())
        );
        // And with no root at all nothing changed.
        assert_eq!(resolve_data_subdir(None, None, None, PRIMARY), None);
    }

    #[test]
    fn a_root_only_subject_is_not_the_primary_kind() {
        use qontinui_types::wire::runner_kind::RunnerKind;
        let root = abs("subject-kind");
        let id = qontinui_runner_lib::instance_env::rooted_instance_id(&root);
        assert_eq!(
            runner_kind_from(None, Some(&root)),
            RunnerKind::Named { name: id }
        );
        assert_eq!(
            runner_kind_from(Some("n".to_string()), Some(&root)),
            RunnerKind::Named { name: "n".into() }
        );
        assert_eq!(runner_kind_from(None, None), RunnerKind::Primary);
    }

    /// The MCP API bind loop must take its port list from [`api_ports_to_try`];
    /// a bind loop that rebuilt `[port, port + 1, port + 2]` inline would
    /// silently re-open the fallback for a subject. Source-level, because the
    /// loop itself binds real sockets.
    #[test]
    fn the_mcp_api_bind_loop_takes_its_ports_from_api_ports_to_try() {
        // The whole `mcp_api` module (root plus `mcp_api/**`): the bind loop
        // lives in `mcp_api/serve.rs` since the split, and a scan of the root
        // alone could no longer see a regression there. PRODUCTION text only:
        // a test that drives the bind loop with an explicit port list (the
        // listener-adoption tests in `serve.rs`) is not a fallback in the loop.
        let src: String = crate::mcp_api::production_files(&crate::mcp_api::mcp_api_source_files())
            .into_iter()
            .map(|(_, text)| text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            src.contains("&crate::instance::api_ports_to_try(port),"),
            "the bind loop no longer asks instance::api_ports_to_try for its ports"
        );
        assert!(
            !src.contains("[port, port + 1, port + 2]"),
            "an inline fallback port list is back in the mcp_api module"
        );
    }

    #[test]
    fn under_a_root_the_api_binds_only_the_requested_port() {
        assert_eq!(api_ports_to_try_for(9881, true), vec![9881]);
        assert_eq!(api_ports_to_try_for(9876, false), vec![9876, 9877, 9878]);
    }

    /// Through the real entry points: with `QONTINUI_INSTANCE_ROOT` in the
    /// process env, `is_secondary()`, `data_subdir()` and
    /// `owns_shared_root_state()` all read the runner as an isolated subject.
    #[test]
    fn a_root_in_the_env_makes_the_live_predicates_read_secondary() {
        let amb = crate::test_env::isolated_ambient();
        let _restore = crate::test_env::EnvVarRestore::capture(&["QONTINUI_PORT"]);
        std::env::remove_var("QONTINUI_PORT");
        assert!(owns_shared_root_state(), "fixture baseline: the primary");
        assert!(!is_secondary());

        let root = amb.dir().join("subject");
        std::env::set_var("QONTINUI_INSTANCE_ROOT", &root);
        assert!(is_secondary());
        assert!(!owns_shared_root_state());
        assert_eq!(
            data_subdir(),
            Some(format!(
                "instance-{}",
                qontinui_runner_lib::instance_env::rooted_instance_id(&root)
            ))
        );
        assert!(!matches!(
            runner_kind(),
            qontinui_types::wire::runner_kind::RunnerKind::Primary
        ));
        assert_eq!(api_ports_to_try(9881), vec![9881]);
    }
}
