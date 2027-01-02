use base64::{engine::general_purpose::STANDARD, Engine};
use std::fs;
use std::sync::OnceLock;
use tauri::Manager;

// Self-alias so `qontinui_runner_lib::…` paths resolve INSIDE this crate too.
//
// The bin reaches lib items by their external path. Modules the bin shares
// with this lib are OWNED here and imported by the bin
// (`pub(crate) use qontinui_runner_lib::X;` in `main.rs`), so each compiles
// once and has one set of statics; `crate_roots_ratchet` (a bin test) fails
// on any module declared in both roots outside its shrinking allowlist.
// Lib code spells some lib paths `qontinui_runner_lib::…` rather than
// `crate::…` — `auth`, `process_helpers`, `machine_identity`,
// `secure_storage`, `env_agent`, `accessibility` and `plan_workunit_adapter`
// all do — and this alias is what makes that spelling resolve here. For
// `auth`, which is still declared in both roots (plan
// `2026-10-04-runner-seven-modules-compile-into-both-crates-and-split-their-process-state`
// Phase 2), it is also what gives its call sites one spelling whichever crate
// compiles it: `qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked`
// works in both.
extern crate self as qontinui_runner_lib;

pub mod accessibility;
// The ONE seam for reading ambient machine state (`~/.qontinui/`, and the env
// that decides where it is), plus the isolation fixture and the canary that
// fails an unguarded test read by NAME instead of by assertion mismatch.
// Plan `2026-09-03-runner-tests-read-ambient-machine-state`.
pub mod ambient;
// The test-binary gate on env-resolved settings writes: a thread holding no
// `env_lock` may not write a settings file into whatever directory the process
// environment names — another test's fixture. Compiled to `Ok(())` outside a
// test binary. Plan
// `2026-11-11-unguarded-test-threads-write-settings-json-into-a-live-fixtures-config-dir`.
pub mod env_write_gate;
// Pure install-interception core (classify + gate + wire types), shared by the
// `qontinui-runner` bin (via `install_effects_producer::intercept`) AND the
// standalone `qontinui-shim` Windows `.exe` shadow stub. Lifted into the lib
// crate because a second bin cannot import from the runner bin's module tree.
// Pure logic only — no async, no coord/keyring deps. See the module doc.
pub mod intercept_core;
pub mod observable_bridge;
// Windows CREATE_NO_WINDOW spawn helpers. Owned by the lib so lib-crate
// modules (`profile_cli`, `env_agent`) can suppress console-window flashes
// too; the runner bin imports this one copy (`main.rs`), so its process-global
// gauges (`LIVE_PIPE_READERS`, `DETACHED_CHILDREN`) exist once per process.
pub mod git_posture;
pub mod process_helpers;
// Deadline-honest bounded run (process creation INCLUDED) for read-only
// probes; reuses `process_helpers` internals, so it lives beside it.
pub mod process_deadline;
pub mod profile_cli;
// Out-of-process PTY holder (plan
// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`): the
// runner's door to spawning a pane's holder. In the LIB crate because it needs
// nothing from the bin; the bin's `terminal::daemon_pane_io` composes it with
// the bin-only instance scoping.
pub mod pty_holder;
// Out-of-process runner discovery: the bound-API-port breadcrumb. In the LIB
// crate for the same reason as `intercept_core` — the WRITER is the runner bin
// (the bind-success arm of `mcp_api::start_server`, right after
// `set_bound_port`) and a READER is the standalone `qontinui-shim` `.exe`, and
// a second bin cannot import from the runner bin's module tree. One module ⇒
// one schema ⇒ writer and reader cannot drift. See the module doc.
pub mod profiles;
// Journey query answer values (plan 2026-09-20-ui-bridge-represents-the-
// users-path-and-the-passage-of-time): registered by `schema_export`, built by
// the bin's `journey::routes`.
pub mod journey_wire;
pub mod relay_envelopes;
pub mod runner_breadcrumb;
// Inherited listening sockets (`sd_listen_fds(3)`: LISTEN_PID / LISTEN_FDS /
// LISTEN_FDNAMES), the one `adopt_or_bind` the API listener goes through, and
// the `/livez` liveness probe that replaces connect-only probes once a socket
// unit can hold the port of a dead runner. In the LIB because it needs nothing
// from the bin and a self-managed predecessor's encoding must be read by the
// same parser (plan
// `2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback`,
// Phase 2).
pub mod listeners;
pub mod schema_export;
pub mod tauri_event_payloads;

// Wire types whose only producers live in the runner BIN, hoisted here so the
// schema-export pipeline (`schema_export`) can see them; the bin re-exports
// each. Session 4e (plan 2026-09-12-residual-work-from-the-april-2026-plan-audit).
pub mod known_issue_types;
pub mod skill_types;
pub mod ui_bridge_action_plan;

// Temp-file-then-rename writer. Owned by the lib and imported by the runner
// bin, so its `TEMP_SEQ` counter is one static per process — the uniqueness
// of its temp paths depends on that. `secure_storage` needs it: the encrypted
// token store MUST be written atomically, or a reader racing the device-JWT
// refresher's ~5-minute rewrite sees a truncated file and reports the store
// corrupt (which, with the fail-closed sign-out marker, reads as a logout the
// operator never performed).
pub mod fs_atomic;

// Bounded reads of a file's END — the one tail reader (`read_tail_lossy` for
// transcript scans, `tail_lines` for log views). In the lib so its core can be
// tested against a synthetic source, and so every reader of a log's end shares
// one bound instead of growing another whole-file read. Plan
// `2026-11-11-runner-glibc-arena-retention-and-whole-log-tail`, Phase 2.
pub mod file_tail;

// Runner instance identity from the process env (`QONTINUI_INSTANCE_NAME`) —
// the ONE primary/secondary predicate. In the lib for the same reason as
// `fs_atomic`: the runner bin's tier-persist guard and the `qontinui_profile`
// bin's headless pair door must agree on "is this a secondary?", and a second
// bin cannot import from the runner bin's module tree. `crate::instance`
// (bin-only — it reaches into `crate::mcp::types`) re-exports it, so there is
// exactly one implementation. See `profiles::promote_tier_to_account`.
pub mod instance_env;

// Exposed for the `qontinui_profile device pair` CLI (and any other binary
// that needs the encrypted token store outside the Tauri runtime). Both
// modules are Tauri-free.
pub mod auth;
/// The one coord `/ws` upgrade (URL shape + per-connect device JWT) every
/// subscriber lane goes through.
pub mod coord_ws;
pub mod fs_perms;
/// Canonical reader for `~/.qontinui/machine.json` — the machine's ONE
/// durable `device_id`. The runner bin imports it, and `auth` must consult it
/// before falling back to its own cache.
pub mod machine_identity;
// Proxy resolution and the ONE proxy-aware WebSocket connect (plan
// `2026-10-10-spec-front-end-phase-9-generic-boundary` Phase 4). In the lib
// beside `coord_ws`, which it serves; the bin's relay and cloud tunnel reach it
// as `qontinui_runner_lib::outbound_net`.
pub mod outbound_net;
pub mod secure_storage;
/// The machine's tenant pin — moved out of the bin-only `session` tree so the
/// LIB can read it too (plan
/// `2026-08-31-coord-mcp-credential-selection-by-binding-provenance` Phase 5a).
/// `coord_doctor` lives here and must probe with the same credential the
/// bin-side proxy selects; duplicating the pin classifier to reach it would
/// re-create, between two readers, exactly the selection divergence Phase 5a
/// exists to close. `session::tenant_pin` re-exports this, so every existing
/// `crate::session::tenant_pin::…` path in the bin keeps resolving.
pub mod tenant_pin;

// MCP tool-output spill store (plan `2026-08-20-runner-mcp-tool-output-spill`,
// Phase 2). In the LIB crate for the SAME reason as `runner_breadcrumb`: the
// WRITER is a second bin (`bin/wrappers_mcp.rs`, the stdio MCP server), a
// second bin cannot import from the runner bin's module tree, and the READER
// must agree with the writer on the on-disk record byte for byte. One module ⇒
// one schema ⇒ writer and reader cannot drift. Builds on `fs_atomic` (whole
// records appear at once or not at all) and `fs_perms` (bodies are stored
// unredacted, so the on-disk control is the one that matters).
pub mod mcp_spill;

// Machine-side dev-environment capture agent (feat/devenv-environments). Runs
// on a developer's machine, captures that machine's real dev-environment
// configuration (SECRET-FREE), and POSTs it to the qontinui-web backend so the
// server computes drift vs a canonical machine. Auth is a per-machine API key
// (`X-Machine-Key: mk_<token>`), NOT a user JWT. Lives in the lib crate so both
// the `qontinui_profile env` CLI and the Tauri runner GUI share one code path.
// Moved out of the binary crate at P4: the bundled cluster is now the runner's
// ONLY database, so the lib-side consumers (env_agent's db_schema pool, the
// `qontinui-specs` CLI) must be able to address it. It had no `crate::`
// dependencies then, so the move was mechanical; it has gained three since:
// `crate::instance_env` (its default data root) and, in its test harness,
// `crate::process_helpers` and `crate::runner_breadcrumb`.
// The one predicate for "this directory is a cargo target dir", shared by the
// embedded-PG test harness here and the bin crate's orphan-target reaper.
pub mod cargo_target_marker;
pub mod embedded_pg;
pub mod env_agent;

// The runner's one circuit-breaker state machine, and the PostgreSQL checkout
// point built on it (plan
// `2026-10-19-runner-pg-unreachable-costs-every-caller-a-pool-timeout`). Lib,
// not bin, because `env_agent` above holds a clone of the boot pool: a
// bin-side breaker could not cover it.
pub mod circuit;
pub mod pg_circuit;

// THE `source()`-chain renderer, shared by the lib and the bin.
//
// Declared INLINE so the nested `error_chain` resolves to `src/util/error_chain.rs`.
// The lib OWNS it; the bin's own `util/mod.rs` re-exports this copy
// (`pub use qontinui_runner_lib::util::error_chain;`) rather than declaring
// the file again, so it compiles once and has one spelling
// (`crate::util::error_chain::error_chain`) on both sides — which is what
// stops a fourth private copy appearing the next time a call site needs a
// cause.
//
// Only `error_chain` is lifted: `util::path_extraction` depends on
// `crate::executor::file_registry`, which exists in the BIN alone, so
// declaring the whole `util` directory here would not compile.
pub mod util {
    pub mod error_chain;
    // The spawn-failure classifier (fd / commit / no_system_resources /
    // task_limit), its per-episode event, the cached memory reading and the
    // EMFILE/ENFILE stamp. LIB-only on purpose: `process_helpers` and the
    // bin's heartbeat and allocator breadcrumb must stamp and read the SAME
    // statics — so every caller spells it
    // `qontinui_runner_lib::util::resource_exhaustion`, and the bin's own
    // `util/mod.rs` must NOT declare it (a second declaration is a second,
    // half-blind static).
    pub mod resource_exhaustion;
    // Key-order-independent JSON canonicalisation. `agent-client-protocol`
    // (the ACP lane) turns serde_json's `preserve_order` on for the whole build, so a
    // `serde_json::Map` keeps insertion order; both crates sort through this
    // one copy (the bin re-exports it).
    pub mod json_canon;
}

// The allocation-failure breadcrumb (plan
// `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated`
// Phase 0): the `GlobalAlloc` wrapper the runner bin registers in `main.rs`,
// and the pre-opened `wedge-incidents.log` handle its failure arm writes
// through. In the LIB so the wrapper and `util::resource_exhaustion` share ONE
// handle; only the runner bin registers the allocator.
pub mod alloc_breadcrumb;

// glibc malloc tuning (plan
// `2026-11-11-runner-glibc-arena-retention-and-whole-log-tail`, Phases 1 and
// 3): the arena cap `main()` applies as its first statement, the allocator
// reading the health monitor takes every tick, and the hourly `malloc_trim(0)`.
// In the LIB so the `arena_cap_holds` integration test applies and measures
// the same cap the runner does. A no-op that says `unsupported` off linux-gnu.
pub mod malloc_tuning;

// Per-local-user connection guard for every runner TCP listener (plan
// `2026-10-04-runner-loopback-api-refuses-other-local-users`): refuses a
// loopback connection whose peer process runs as a different OS user. In the
// LIB because the `:9876` API (bin) and the pairing / Cognito callback
// listeners (lib) all wrap their listeners with it.
pub mod peer_user_guard;

// Device-pairing flow (headless + browser-mediated). Lifted out of
// `bin/qontinui_profile.rs` so both the CLI and the Tauri runner GUI
// share one code path. See `pair.rs` for the canonical wire shapes.
pub mod pair;

// The qontinui-web FRONTEND origin (pages like /connect-runner), distinct from
// its API origin. Shared by the runner's `api_config` and `pair`.
pub mod web_origin;

// Cognito Hosted-UI sign-in (RFC 8252 PKCE). Phase 5 of the
// unified-Cognito-identity plan. Tauri-free (loopback + system browser); the
// `cognito_sign_in` Tauri command in `commands::auth` drives it.
pub mod cognito;

// Claude Code process-topology env markers and the strip rule that governs
// them (plan `2026-07-28-runner-transcript-persistence-env-leak`). One home for
// the marker names so the spawn-site strips, the startup warning and the
// `coord doctor` check can never disagree on the spelling.
pub mod claude_env;
/// Long-lived Claude OAuth tokens (`claude setup-token`) stored per account in
/// `<config dir>/settings.json` — the one reader account selection, the usage
/// probe, the warm path and the doctor share.
pub mod claude_oauth_token;

// The per-CLI profile manifest (plan
// `2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy`,
// Phase 4): one `CliProfile` per AI CLI, served to the frontend. In the lib so
// the shim bin and `qontinui-pr` can read the same data as the runner.
pub mod cli_profile;

// `coord doctor` self-check (plan 2026-06-13 Phase 4). Lifted into the lib so
// BOTH the standalone `coord_doctor` bin and the in-app Tauri command
// (`crate::coord_doctor` in the runner binary) share one driver + formatter +
// the 7-check wiring. Reuses the lib's `auth`/`pair`/`secure_storage`/`profiles`
// modules (which compile into the runner binary too), so the bin and the
// command produce an identical report.
pub mod coord_doctor;

// `config report` — the effective configuration by layer, with per-value
// provenance (plan 2026-08-20-effective-config-provenance-and-env-generation).
// In the lib for the SAME reason as `coord_doctor`: the standalone
// `config_report` bin and the in-app Tauri command share one layer table, one
// driver and one formatter. Ten of the fifteen layers live in BIN-only modules,
// so their readings are injected as data via `ConfigReportInputs` — the
// `DoctorInputs` pattern — and the headless bin honestly reports them as
// `Unknown` rather than omitting the rows.
pub mod config_report;
pub mod coord_mcp_config;

// Env GENERATIONS — the Phase 3 half of the same plan. The runner's process
// env, the once-in-`main()` launch snapshot and the env a PTY child actually
// receives are three different ages of the same variable (on Windows the PTY
// one is genuinely FRESHER: `portable-pty` re-reads the HKCU/HKLM `Environment`
// registry keys over the process env), which is why an operator's flag flip is
// three restarts deep. This module models those generations, diffs them, and —
// the security-critical part — withholds credential-classed values at the MODEL
// layer, so a value that must not be printed never reaches a renderer at all.
// In the lib for the same reason as `config_report`: shared types + one
// byte-stable formatter; the CAPTURE of each generation is bin-side, since
// `launch_env` and `terminal` are BIN-only modules.
pub mod env_generations;

// Tier-0 "Looping Agent" pure core (plan `merge-shepherd-fixer-PLAN.md`
// Phase 1): registry types + JSON store, rendered-grid idle/context-low
// predicates, the supervisor's per-tick decision core, and the bundled
// playbook + prompt builders. Lives in the lib crate so the whole decision
// surface is type-checked and tested by `cargo test --lib` (the runner bin's
// module tree is silently skipped by `--lib`); the impure glue that spawns
// visible tabs lives in the bin at `src/looping_agent_supervisor.rs`.
pub mod looping_agent;

// Wind-down eligibility (plan `2026-09-13-drained-runner-never-reaches-idle`,
// Phase 1): the pure verdict "may a drained runner close this session?" plus
// the grid-idle continuity tracker behind it. In the lib crate for the same
// reason as `looping_agent`: the whole decision is `--lib`-tested, while the
// impure observation glue lives in the bin (`terminal::session`,
// `mcp::restart_readiness`).
pub mod wind_down;

// "Did the server evaluate this request and refuse it, or did the transport
// blip?" — the ONE structural-vs-transient HTTP classifier, plus the denial
// tags a server names on the refusal. In the lib for the same reason as
// `fs_atomic` and `instance_env`: it was sole-sited in the BIN crate
// (`ci_node::reporting`), `plan_workunit_adapter` below needs the identical
// judgement on its coord writes, and a lib module cannot import from the runner
// bin's module tree. So the classifier MOVED here rather than being copied —
// two consumers in two crates must not be able to drift on this judgement. The
// bin reaches it as `qontinui_runner_lib::http_disposition`. Plan
// `2026-08-31-plan-adapter-retry-classification-unified`, Phase 2.
pub mod http_disposition;

// Harness markdown -> work-unit adapter (plan
// `2026-06-18-harness-markdown-to-workunit-adapter`, P2 of the plan-decoupling
// program). Phase 1 = the pure parser that turns operator plan markdown into a
// structured work-unit (slug + opaque status + phase sub-units + dependency
// edges), richer than coord's old slug+status projection. Later phases add the
// push client + trigger as siblings under this module.
pub mod plan_workunit_adapter;

// Compile-time build provenance for `/health` (plan
// `2026-08-23-build-provenance-assertion`, Phase 4): reads back the tree-state
// stamps `build.rs` emits. In the LIB crate so any crate's `/health` builder
// reads the one definition.
pub mod build_provenance;

// "Is this file a real native executable image?" — the one definition the
// identity-shim materializer uses to decide whether the `qontinui-pr` session
// CLI and the `qontinui-shim` stub may be published onto a terminal's PATH.
// Plan `2026-09-27-qontinui-pr-zero-byte-sidecar-placeholder-published-as-session-cli`.
pub mod native_executable;

// Wedge diagnostics (Phase 4 of
// `2026-08-30-runner-blocking-pool-exhaustion-and-wedge-diagnostics`). In the
// LIB crate so both crates' `spawn_blocking` sites share ONE counter.
pub mod wedge_diagnostics;

// The threads the Tauri commands run on. In the LIB crate because the freeze
// record above names the command that is running.
pub mod command_lane;

// Runtime scheduling-lag probe (plan
// `2026-10-19-runner-ui-wedge-signal-fires-when-the-app-runtime-is-starved-by-process-spawns`,
// Phase 0). In the LIB crate so `/health` (bin) and the heartbeats read ONE
// registry, and so its tests run under `--lib`.
pub mod runtime_lag;

// Panic supervisor for the long-lived background loops (plan
// `2026-09-03-coord-row-get-panic-class-closed-by-lint-and-supervisor` Phase
// 4). In the LIB crate because both crates start loops — `fleet`/`terminal`
// in the bin, `plan_workunit_adapter` here — and `/health` must read ONE
// registry. Restart-on-panic with a bounded backoff; nothing on the recording
// path awaits or touches PG.
pub mod worker_supervisor;

// Claude Code session archive (plan
// `2026-08-26-claude-code-session-repository-in-qontinui-web`, Phase 1). The
// account-home scanner, the long-lived-credential DETECTOR (never a redactor —
// see the module doc), the tenant-attribution rules of §3.6 and the
// `POST /api/v1/session-repository` sink. It lives in the LIB crate because
// `qontinui-pr` (`bin/qontinui_cli.rs`) is a separate crate root that can only
// reach `qontinui_runner_lib`, and the runner's own copies of the discovery and
// account-labelling rules now delegate here rather than being duplicated.
pub mod session_archive;

/// Repo → owning-tenant resolution with TTL'd caches (Phase 6 of
/// `2026-08-29-runner-work-scoped-writes-default-tenant-credential`). In the
/// lib crate because the plan adapter above is its principal consumer.
pub mod repo_tenant;

/// The context-size reading of a Claude Code `Stop` event (plan
/// `2026-10-28-one-session-lifecycle-authority` Phase 82, folding
/// qontinui-claude-config#1915). Pure; the `/lifecycle/hook` route (Phase 83)
/// is its consumer.
pub mod stop_context;

// ============================================================================
// Test-only: shared process-wide env lock
// ============================================================================

/// The shared env lock, the env-restoring RAII guard and the
/// `isolated_ambient()` fixture, kept at their historical path.
///
/// **They are re-exports now, not definitions.** Both used to be declared once
/// per crate root on the reasoning that "the lib test binary and the runner-bin
/// test binary run as separate processes, so each defines its own". That is
/// true of the two TEST BINARIES and false of the two STATICS: the runner-bin
/// test binary links this rlib, so a `main.rs` lock and a `lib.rs` lock are two
/// different mutexes in ONE process — and a fixture that takes one excludes
/// nothing holding the other. `ambient::test_support` owns the single
/// definition; `main.rs::test_env` re-exports the same items.
/// Plan `2026-09-03-runner-tests-read-ambient-machine-state`.
#[cfg(test)]
pub(crate) mod test_env {
    pub(crate) use crate::ambient::test_support::*;
}

/// Marks this test binary as a test process at load time, before any test
/// runs, so `auth::AuthManager` never reaches the developer's real OS keychain
/// (Windows Credential Manager, macOS Keychain, Secret Service) from a unit
/// test — whether or not the run set `QONTINUI_DISABLE_KEYCHAIN`. The test
/// below fails if the hook did not run, so a linker that dropped it cannot
/// silently re-open the keychain. Plan
/// `2026-10-05-runner-unit-tests-write-to-the-real-os-keychain`.
#[cfg(test)]
mod keychain_test_guard {
    #[ctor::ctor]
    unsafe fn deny_os_keychain_in_tests() {
        crate::auth::deny_os_keychain_for_this_test_process();
    }

    #[test]
    fn this_test_binary_is_marked_before_any_test_runs() {
        assert!(
            crate::auth::os_keychain_denied_for_this_test_process(),
            "the load-time hook did not run: AuthManager could reach the real OS keychain"
        );
    }
}

// ============================================================================
// Main window label abstraction
// ============================================================================

/// The main window label. Always `"main"` — the window is created
/// programmatically in `.setup()` for both primary and secondary
/// instances. Secondary instances get an isolated WebView2 profile via
/// `data_directory()` but share the same label.
///
/// Set once at startup by `main.rs` via [`set_main_window_label`] and read
/// by all callsites via [`get_main_window_label`].
static MAIN_WINDOW_LABEL: OnceLock<String> = OnceLock::new();

/// Set the main window label. Call exactly once from `main.rs` during setup.
pub fn set_main_window_label(label: &str) {
    let _ = MAIN_WINDOW_LABEL.set(label.to_string());
}

/// Get the main window label. Returns `"main"` if never explicitly set.
pub fn get_main_window_label() -> &'static str {
    MAIN_WINDOW_LABEL
        .get()
        .map(|s| s.as_str())
        .unwrap_or("main")
}

/// Convenience: get the main WebviewWindow from an AppHandle.
/// Uses the label from [`get_main_window_label`].
pub fn get_main_window(app: &tauri::AppHandle) -> Option<tauri::WebviewWindow> {
    app.get_webview_window(get_main_window_label())
}

/// Read an image file and return it as a base64 data URL
#[tauri::command]
fn read_image_as_base64(path: String) -> Result<String, String> {
    // Read the file
    let data = fs::read(&path).map_err(|e| format!("Failed to read file: {}", e))?;

    // Determine MIME type from extension
    let mime_type = if path.to_lowercase().ends_with(".png") {
        "image/png"
    } else if path.to_lowercase().ends_with(".jpg") || path.to_lowercase().ends_with(".jpeg") {
        "image/jpeg"
    } else if path.to_lowercase().ends_with(".gif") {
        "image/gif"
    } else if path.to_lowercase().ends_with(".webp") {
        "image/webp"
    } else {
        "application/octet-stream"
    };

    // Encode to base64 and return as data URL
    let base64_data = STANDARD.encode(&data);
    Ok(format!("data:{};base64,{}", mime_type, base64_data))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window(crate::get_main_window_label()) {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![read_image_as_base64])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
