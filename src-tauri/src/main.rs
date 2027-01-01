// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// Increase recursion limit for large serde_json::json! macros in database export
#![recursion_limit = "256"]
// Allow dead code: many modules are in active development with planned integrations
#![allow(dead_code)]
// Allow complex types: API response types are intentionally detailed
#![allow(clippy::type_complexity)]
// Allow many arguments: refactoring to structs is tracked separately
#![allow(clippy::too_many_arguments)]

mod action_service;
// Plan `2026-07-28-migrate-claude-md-into-qontinui.md` Phase 4c — runner-side
// enforcement of the coord agent registry at every spawn funnel site.
// Implements the served clause `agent-spawn-authorization`
// (`policy/production-and-cost`).
mod agent_authorization;
mod agent_claims;
// Plan `2026-07-29-account-versioned-agent-commands.md` Phase 3 — resolves the
// slash commands provisioned into a spawned session's `.claude/commands/`:
// embedded defaults (`fleet_commands`), optionally overridden per account via
// the qontinui-web HTTP API, with a disk cache so an offline start keeps the
// user's own commands.
mod agent_commands;
mod agent_daemons;
// Resolution of the SKILLS provisioned into a spawned session's
// `.claude/skills/` — `fresh fetch -> disk cache -> embedded default`, the
// exact sibling of `agent_commands`. Named `agent_skills`, never `skills`:
// `crate::skills` is the automation-template registry.
mod agent_skills;
// Plan `2026-11-13-acp-client-lane-for-acp-native-clis`: the headless ACP
// client lane (Gemini CLI / OpenCode / Codex-via-codex-acp ...). Declared in the
// bin only -- it spawns through `agent_runtime::finalize_headless_child_env`.
mod acp_session;
// One process-wide pooled `reqwest::Client` for the per-agent coord
// daemons. Replaces per-request `Client::new()` on the tick paths, which
// reuses no connection and burned the machine's whole ephemeral port
// range during the 2026-08-07 refresh storm (Tcpip 4231). See the module
// doc for the incident.
mod agent_http;
mod agent_pusher;
// Plan `2026-05-19-coordinator-production-readiness.md` Phase 4 —
// coord-driven Claude Code subprocess runtime. Subscribes to spawn-
// requests on coord WS, materializes worktrees, spawns the `claude`
// CLI, heartbeats the claim, forwards stdout/stderr to coord logs.
mod agent_runtime;
mod agent_token;
mod agent_worktree;
mod agentic_verification;
mod ai_pricing;
mod ai_provider;
mod ai_router;
mod ai_workflows;
pub mod api_config;
mod api_request;
mod asset_headers;
mod auth;
mod auto_commit;
mod automation_stack; // Can this box drive a GUI? — /health `automationStack` + the shared $DISPLAY resolution
mod backup;
mod boot_stage; // How far the boot got toward binding the listener — read by the wedge detector
mod build_drift;
// Which RUNG answered for each capability this binary delivers — the spine of
// the published-vs-development parity check
// (plan 2026-08-31-published-build-parity-check). Deliberately in the BIN crate
// rather than the lib alongside `config_report`: every capability it inventories
// is resolved by a bin-only module (`bundled_resources`, `workspace_paths`,
// `spec_api`, `fleet_*`, `agent_runtime`, `agent_commands`, `slash_commands`),
// and the plan's Design decision 1 requires the SHIPPED app binary to emit it —
// `bundle.externalBin` ships only two sidecars, so a helper bin would not be in
// the installer and could not answer the question at all.
/// The canonical-generation rung: the runner's bare mirror of
/// `qontinui-claude-config`, refreshed off the spawn path.
mod canonical_corpus;
mod capability_manifest;
mod check_executor;
mod check_generation;
mod ci_node;
mod claim_auth; // Which credential a coord claim write presents (plan 2026-10-15-main-merge-claims-are-takeable-by-any-caller Phase 4a)
mod claude_accounts;
mod claude_cli_spawn;
mod claude_cli_update;
mod claude_protocol;
mod claude_session;
mod click_overlay;
mod commands;
mod comparison;
// The secrets a condition-check frame carries: held per session, typed only
// by the SDK `type` action, scrubbed from every `/ui-bridge/sdk/*` response
// (plan 2026-11-06-a-regression-test-run-is-judged-by-what-it-covered-and-a-silent-run-reads-unknown,
// Phase 13). Its own module so `agent_runtime` gains only the calls.
mod condition_secrets;
mod config;
mod config_facade;
/// In-app layered configuration report. The driver + formatter live in the lib
/// (`qontinui_runner_lib::config_report`); this module injects the readings for
/// the BIN-only layers, the way `coord_doctor_cmd` injects the bound API port.
mod config_report_cmd;
mod config_storage;
mod constraint_engine;
mod container;
mod context;
mod coord_doctor_cmd;
mod coord_drain_state;
mod coord_http;
mod coord_mcp;
pub(crate) use qontinui_runner_lib::coord_mcp_config;
// Plan 2026-09-20-a-sessions-tenant-follows-its-repo-and-every-coord-answer-names-its-tenant
// Phase 2 — compare each coord answer's tenant with the session repo's tenant.
mod coord_mcp_tenant;
// The OUTSIDE observer of coord's own liveness — the one fault class coord's
// leader-gated pager cannot report about itself (plan
// 2026-09-12-merge-train-alerts-page-a-reader-and-act-on-nothing Phase 3b).
// Its cadence is hosted by `session::coord_sync`'s heartbeat loop; it lives
// in the runner process and NEVER in the dev-only supervisor.
mod coord_outside_observer;
mod coord_questions;
mod cost_management;
mod crash_dumps;
mod crash_observability;
// Ratchet: no module may be declared in both this root and `lib.rs`.
#[cfg(test)]
mod crate_roots_ratchet;
mod credential_helper;
mod database;
mod debug_lifecycle;
mod deconflict;
mod demo_workflows;
mod dev_services;
mod dirty_poller;
mod discoveries;
mod display;
mod doctor;
mod dom_capture;
mod drain;
mod egress; // Plan 2026-10-10-spec-front-end-phase-9-generic-boundary Phase 7 — per-tenant egress switches
#[cfg(test)]
mod runner_close_sites;
#[cfg(test)]
mod runner_spawn_sites;
#[cfg(test)]
mod spawn_key_guard;
// The runner upgrades itself: preflight, executor, rollback guard, probation
// (plan 2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback, Phase 5).
mod runner_upgrade;
// `embedded_pg` lives in the LIB crate as of P4 (lib-side consumers need it).
// Re-bound here as `pub(crate)` so every existing `crate::embedded_pg::...`
// path in this binary - including mcp_api.rs's /health reporting - keeps
// resolving unchanged.
pub(crate) use qontinui_runner_lib::embedded_pg;
// The cargo-target marker predicate lives in the lib crate (the test harness
// needs it there); re-bound here for the orphan-target reaper.
pub(crate) use qontinui_runner_lib::cargo_target_marker;
mod error;
mod error_monitor; // Must be declared before error (error re-exports ErrorSeverity from error_monitor)
mod event_system;
mod execution_context;
mod execution_core;
mod executor;
mod exploration;
mod external_volume;
mod findings;
mod fixer;
// Row 2 Phase 1 (fleet topology + per-device budget). Detects local
// resources on startup and POSTs role + budget to `coord.devices`
// (was `coord.machines` pre-Phase-3-Unified-Devices-Registry) so
// `GET /coord/fleet` can answer "where do I have agent capacity?".
mod fleet;
mod fleet_agents;
// This device's row of coord's free-resource model, cached for a minute: the
// loopback `GET /fleet/capacity` and in-process sizing read it (plan
// 2026-11-05-one-free-resource-model-places-sessions-builds-and-ci, Phase 6).
mod fleet_capacity;
mod fleet_commands;
mod fleet_skills;
mod flow_control;
mod follow_up;
pub(crate) use qontinui_runner_lib::fs_atomic;
pub(crate) use qontinui_runner_lib::fs_perms;
mod git_status_subset;
// D5 Phase 1 — Git Supervision Channel. Consumes git/spec events from the
// existing `trigger_system` (via the `SupervisionProposal` action variant)
// and routes them into a bounded in-process ring buffer + Tauri event
// channel for the frontend supervision hook.
mod git_supervision;
// The single resolver for "which branch does this repo land on" — shared by
// the worktree census, the reclaim-safety probe, the fleet tree publisher and
// the build-drift baseline, none of which may assume `origin/main`.
mod git_trunk;
// D4+D6 Blind-Spot Recommender (Phase 2): proactive enumeration of regions
// no live observer's scope covers, ranked by information value.
mod blind_spots;
// Runner-local GitHub REST budget meter + ETag cache (plan
// `2026-08-30-github-rest-budget-is-structurally-oversubscribed`, Phase A).
// The runner spends the operator's USER token (`gh auth token`) at ~62 req/min
// and exported nothing about it; this is the counter, the gauge, the cache and
// the credential-identity answer. Phase B wires the call sites.
mod github_budget;
mod graphql;
mod health_monitor;
mod heartbeat;
mod helper_tasks;
mod install_effects_producer;
mod instance;
mod instance_health;
mod instance_manager;
mod ipc_registry; // Per-module Tauri IPC groups + name router (plan 2026-10-02-split-run-app-invoke-handler)
mod iteration_bundle;
mod journey;
mod knowledge_acquisition;
mod known_issues;
// The launch capacity this device publishes to coord (plan
// 2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling, Phase 2).
mod launch_capacity;
mod launch_env;
mod log_consolidation;
mod logging;
// Tier-0 looping-agent supervisor GLUE (spawn/nudge/relaunch/respawn over the
// continuation-terminal recipe). The PURE core (registry/idle/policy/playbook)
// lives in the lib crate at `qontinui_runner_lib::looping_agent` so it is
// covered by `cargo test --lib`.
mod looping_agent_coord;
mod looping_agent_supervisor;
pub(crate) use qontinui_runner_lib::machine_identity;
mod macros;
mod mcp;
mod mcp_api;
mod mcp_client;
mod mcp_embedded;
mod memory;
mod meta_optimizer;
mod middleware;
mod model_catalog;
mod observer_registry;
mod off_runtime;
mod online_learning;
mod orchestration_loop;
mod orchestration_loop_configs;
mod orchestrator;
/// Kernel pool, kernel objects and OS process-creation latency, measured on
/// EVERY instance by one `os-health` thread (plan
/// `2026-10-19-fleet-is-blind-to-kernel-object-leaks-and-os-process-creation-latency`).
mod os_health;
mod otel;
mod outbound_trace; // Plan 2026-07-08-ui-bridge-reach-and-verify-gated-flows P5 — redacted outbound-call trace
mod paths;
mod planning_bridge;
mod playwright;
mod pm_detect;
mod process_capture;
pub(crate) use qontinui_runner_lib::process_deadline;
pub(crate) use qontinui_runner_lib::process_helpers;
/// The durable record of every resource-guard refusal or deferral, posted to
/// coord with the box's stats (plan
/// `2026-11-24-pressure-stops-record-box-stats-in-coord`, Phase 3). Every
/// hook site is a `resource_guard` verdict.
mod pressure_stop;
/// Projects dashboard — the server-side join over the saved-project
/// registry (`ProjectSnapshot`). See `commands::saved_projects` for the
/// registry itself.
mod projects;
mod prompt_library;
mod prompt_snippets;
mod prompts;
/// The `qontinui-provenance:` frontmatter key both fleet provisioners stamp.
mod provenance;
/// Excludes the paths the fleet provisioners wrote from the checkout's `git status`.
mod provision_exclude;
/// The shared tracked-destination guard every fleet provisioner consults.
mod provision_guard;
mod rag;
mod recording;
// The coord recurring-agent reconciler (plan
// 2026-10-29-recurring-agents-declared-in-coord-reconciled-by-runner Phase 4b),
// started beside the scheduler on the primary runner only.
mod recurring_agent_reconciler;
mod reflection;
mod regression_api;
mod renderer_health; // `/health` webviewRenderer: one watchdog sample as a reading with a verdict
mod renderer_process; // Which WebKitWebProcess children are ours, and retiring one whose window is gone (Linux)
/// Renderer-memory self-watchdog (plan
/// `2026-06-09-runner-renderer-memory-watchdog-and-twin-slo`, Phase 1 + the
/// Phase 3.1 producer): samples the WebView2 subtree's working set, self-heals
/// through `webview_recovery`'s pong-verified ladder before a hard OOM, and
/// publishes the memory/reload telemetry the device heartbeat reports.
mod renderer_watchdog;
mod repo_detection;
/// Spawn-time resource gate (plan
/// `2026-08-07-runner-resource-guard-and-session-protection` §Part D). Top-level
/// rather than under `terminal::` because both spawn seams it guards — the PTY
/// (`terminal::session`) and the secondary runner process (`instance_manager`) —
/// sit in different subtrees.
mod resource_guard;
mod restate;
mod rework;
mod routing;
mod runtime_env;
mod safe_lock;
mod saved_api_requests;
mod scenarios;
mod scheduler;
mod scheduler_command;
mod scheduler_limit_relaunch;
mod scheduler_probe;
mod scheduler_remote_agent;
mod scheduler_script;
mod scheduler_service;
mod scheduler_start_recheck;
mod schema_registry;
mod screen;
mod sd_notify; // Plan 2026-10-19 ci-node Phase 2b — systemd READY/WATCHDOG, readiness-gated
mod sdk_features;
mod shutdown_signals; // SIGTERM/SIGHUP run the graceful quit (clean marker + request_force_close) off a self-pipe watcher; a kernel alarm backstop keeps a wedged runner dying
pub(crate) use qontinui_runner_lib::secure_storage;
mod security;
mod semantic_conventions;
/// Which `.claude/` tree a spawned session is served, measured at the seam
/// for the `[served-corpus: …]` header line of `QONTINUI_RUNNER_CONTEXT`.
mod served_corpus;
mod server_mode;
mod session; // Plan 2026-05-22-coord-native-session-coordination Phase 2 — unified Session primitive
mod session_placement; // Runner page/terminal/window placement on the session census + debounced early census post (plan 2026-11-16-runner-page-name-reaches-the-coord-session-identity-card, Phase 4)
mod session_pr_reconciler; // Runner-local per-session PR attribution → project.session_prs (Terminal dropdown)
                           // Hook-free, runner-side WIP-attribution capture (mirrors fleet::tree_publisher).
                           // Reads each hosted session's transcript and POSTs file-edit attribution to
                           // coord. Gated OFF by default (COORD_SESSION_ATTRIBUTION_ENABLED).
mod session_attribution;
mod session_bus; // Session Bus Phase 3b — gated directed-message delivery executor
mod settings;
// Model gateway (plan 2026-10-09-spec-front-end-of-the-software-factory Phase 9, D12):
// where every model call goes when an install declares a gateway.
mod model_gateway;
// `startup_panic` is a minimal, dep-free panic-hook installer called from
// the very top of `main()` so early-init crashes (DB connect, Tauri builder,
// axum router construction) write a `runner-panic.log` the supervisor can
// pick up. Must come before any module that panics during static init.
mod generation_rules;
mod skills;
mod slash_commands;
/// The synchronous steps of a session spawn (the PTY create, the session-cwd
/// provisioning), run on the blocking pool instead of an async worker. Plan
/// 2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap, D2.
mod spawn_off_worker;
mod spawn_placement;
mod spec_api;
mod spec_experimentation;
mod spec_utils;
mod startup_panic;
mod state_discovery;
mod state_explorer;
mod state_machine_configs;
mod step_event_builder;
mod step_executor;
mod step_injection;
mod step_metadata;
mod step_output;
mod step_registry;
mod step_types;
mod steps;
mod storage;
pub(crate) mod str_utils;
mod subagent;
mod summary_generator;
mod tauri_app_handle;
mod tauri_command_audit;
mod terminal;
mod test_executor;
mod test_orchestrator;
mod ticket_system;
mod tiered_info;
mod timeout_config;
mod trace_api;
mod tracing_layers;
// In-process process-TREE kill (no `taskkill` spawn) for the runner's Windows
// kill paths — plan 2026-10-19-served-corpus-probe-budget-excludes-process-creation.
#[cfg(windows)]
mod tree_kill;
mod trigger_system;
mod tunnel;
mod ui_bridge_evaluate;
mod ui_bridge_invoke;
mod ui_bridge_invoke_probe;
mod ui_bridge_plugin;
mod ui_error;
mod ui_ping;
mod ui_thread_probe;
mod unattended_spawn_gate; // Plan 2026-10-28-runner-spawn-bursts-overwhelm-the-box Phase 2 — pace + hold unattended PTY spawns
mod unified_ai_session;
mod unified_workflow_executor;
mod unified_workflows;
mod util;
mod validation;
mod verification;
mod vga;
mod video_recorder;
mod vision;
mod wake_handler; // Phase F.1 — qontinui:// custom-URL deep-link wake handler
mod webview_recovery; // Dead-webview detection (WebView2 ProcessFailed) + in-process recovery
mod win32_compat;
mod window_assignments;
mod window_freeze_notice; // What the person is told when the window freezes
mod window_manager;
mod window_placement;
mod workflow;
mod workflow_event_bus;
mod workflow_generation;
mod workflow_queue;
mod workflow_state;
// The single door to "where do the Qontinui repo checkouts live?" — the
// `paths.workspace_root` setting, its one-time bridge migration, and the thin
// wrapper over the shared `qontinui_types::paths` resolver. See
// plans/2026-08-04-remove-hardcoded-machine-paths-from-product-code.md.
mod workspace_paths;
// The one-time bridge from the retired plan-adapter env shim into the
// `paths.plans_dir` setting — same shape as the workspace-root migration
// above, and the ONLY place in the runner that names that variable.
// See plans/2026-09-05-plans-dir-is-env-only-and-unreachable-in-the-product.md.
mod plans_dir_migration;

// The sibling door to "where is this crate-bundled asset at runtime?" — the
// Tauri resource resolver, the dev-checkout rung derived from `workspace_paths`,
// and the shared existence rule. Separate from `workspace_paths` on purpose: an
// asset shipped inside the installer and a file that exists only in a developer
// checkout are different things, and resolving one as the other is a wrong
// answer that looks right on the author's machine. Same plan, slice 5 Phase 6.
mod bundled_resources;

// Stream E (Flywheel) Step 11 — end-to-end integration test module. The
// file-level `#![cfg(all(test, feature = "spec-authoring"))]` ensures it
// only compiles when running tests with the feature enabled.
#[cfg(test)]
mod flywheel_e2e_tests;

// Phase 9 of the runner tier-decoupling rollout — calibration matrix
// covering Tier 0 / 1 / 2 boundary invariants.
// See plans/2026-05-20-runner-tier-decoupling.md.
#[cfg(test)]
mod tier_matrix_tests;
// Source invariant: every test fn that writes `std::env` holds the ONE shared
// env lock (`crate::test_env::env_lock()`), so an unlocked writer cannot race a
// correctly-locked test. Parses `src/**/*.rs` with `syn`.
// Plan `2026-08-25-runner-test-suite-env-isolation` Phase 2.
#[cfg(test)]
mod env_write_lock_guard;
// Door-level tests for the lib's `env_write_gate`: a thread holding no
// `env_lock` cannot write an env-resolved settings file into a live fixture.
// Plan `2026-11-11-unguarded-test-threads-write-settings-json-into-a-live-fixtures-config-dir`.
#[cfg(test)]
mod env_write_gate_door_tests;
// Source invariant: every test-lock constructor takes `env_lock()` FIRST (a
// child of the env lock in the test-lock hierarchy) or is marked and audited
// standalone, so no two test locks can be taken in opposite orders and hang
// `cargo test`. Plan
// `2026-10-02-plan-capture-test-pin-and-env-lock-are-taken-in-opposite-orders-so-one-cargo-test-run-can-deadlock`.
#[cfg(test)]
mod env_test_lock_hierarchy_guard;
// Source-scan ratchets for the deny lints that grandfather sites with a
// fn-level `#[expect]` (`clippy::disallowed_methods` for `Row::get`,
// `clippy::string_slice`): each count only falls, and each gate stays wired.
// Plans 2026-09-03-coord-row-get-panic-class-closed-by-lint-and-supervisor and
// 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate.
#[cfg(test)]
mod expect_ratchet;
// A harness runner and a subject runner (QONTINUI_INSTANCE_ROOT) on one host:
// the subject driven through the real writers leaves the harness's files
// byte-identical. Plan
// `2026-10-04-a-subject-runner-must-be-fully-isolated-from-the-harness-runner`
// Phase 3.
#[cfg(test)]
mod subject_isolation_harness;
mod turn_ending_shadow;
mod worktree;
mod wrappers;
mod zombie_sweep;

/// ONE budget, ONE clock for the whole window-close teardown.
///
/// Plan `2026-08-19-runner-blocked-ui-thread-cannot-be-closed`, Phase 2 step 2.
///
/// Before this module the close path carried FOUR hand-rolled deadlines that
/// did not know about each other:
///
/// | old site | value | what it actually bounded |
/// |---|---|---|
/// | shutdown-thread poll join | 3 s | the bridge/ADB/extractor thread only |
/// | drain clamp | 8 s | `drain` step (b) only |
/// | `sleep` before `app_handle.exit(0)` | 1.5 s | nothing — it started at handler return |
/// | force-exit watchdog | 3 s | nothing above it — armed LAST |
///
/// The watchdog now arms FIRST, so its grace is a real ceiling on user-visible
/// close latency — and that is exactly why 3 s became the wrong number: the
/// drain alone is budgeted 8 s, so a 3 s ceiling starting at handler entry
/// would force-exit mid-`git stash create`, mid-`taskkill` or mid-fsync and
/// lose the WIP the drain exists to save.
///
/// The arithmetic, which the `budget_components_sum_to_the_worker_budget` test
/// pins:
///
/// ```text
///   SHUTDOWN_JOIN_BUDGET    3 s   bridges + ADB reverses + extraction executor
/// + EXIT_DRAIN_BUDGET       8 s   drain: turn-flush + WIP refs + coord claims
/// + TERMINAL_CLOSE_BUDGET   5 s   TerminalManager::close_all (O(terminals))
/// + AI_KILL_BUDGET          4 s   orphaned-AI tree-kill loop (O(live agents))
/// + MISC_SECS               2 s   ci_node cancel, close_all_sessions, shutdown
///                                 marker, port breadcrumb, and the grace given
///                                 to the four async cleanup tasks
/// ─────────────────────────────
/// = WORKER_BUDGET          22 s   the off-thread sequence, end to end
/// + FORCE_EXIT_MARGIN       3 s
/// ─────────────────────────────
/// = FORCE_EXIT_BUDGET      25 s   the absolute watchdog armed at handler entry
/// ```
///
/// These are CAPS, not costs: a healthy close still completes in ~1.2 s. The
/// numbers only decide how long the runner is willing to wait before it stops
/// being polite — and the user sees the window vanish immediately either way,
/// because the close handler hides it before the worker starts.
mod shutdown_budget {
    use std::time::{Duration, Instant};

    // The step caps, in seconds, so the total below is COMPUTED from them
    // rather than restated. Widening a step without widening the total is then
    // impossible by construction — which matters, because that mistake turns
    // the force-exit watchdog from a backstop into a truncator, i.e. exactly
    // the pre-existing bug re-introduced.

    /// Bridge manager `remove_all`, ADB forward/reverse release, and the
    /// Python extraction-executor stop. Unchanged from the old
    /// `SHUTDOWN_JOIN_DEADLINE_MS`.
    const SHUTDOWN_JOIN_SECS: u64 = 3;

    /// `drain::drain` — turn-flush + persister drain, WIP-ref capture, coord
    /// claim heartbeats. Unchanged from the old `min(configured, 8s)` clamp.
    const EXIT_DRAIN_SECS: u64 = 8;

    /// `TerminalManager::close_all`. Previously UNCAPPED: per terminal it is a
    /// process-tree kill plus two 2 s thread joins plus a recursive
    /// `remove_dir_all`, i.e. ≈ N × 4 s.
    const TERMINAL_CLOSE_SECS: u64 = 5;

    /// The orphaned-AI-process tree-kill loop. Previously UNCAPPED and serial,
    /// with roughly one entry per live agent.
    const AI_KILL_SECS: u64 = 4;

    /// Everything cheap that is not separately budgeted: `ci_node::shutdown_all`
    /// (cancel tokens), `close_all_sessions` (µs/session), the shutdown-marker
    /// write, the port-breadcrumb removal, and [`ASYNC_CLEANUP_GRACE`].
    const MISC_SECS: u64 = 2;

    /// The whole off-thread teardown sequence, in seconds — the SUM, not a
    /// separately maintained number.
    const WORKER_SECS: u64 =
        SHUTDOWN_JOIN_SECS + EXIT_DRAIN_SECS + TERMINAL_CLOSE_SECS + AI_KILL_SECS + MISC_SECS;

    /// Slack between "the worker should be done" and "terminate regardless".
    const FORCE_EXIT_MARGIN_SECS: u64 = 3;

    pub const SHUTDOWN_JOIN_BUDGET: Duration = Duration::from_secs(SHUTDOWN_JOIN_SECS);
    pub const EXIT_DRAIN_BUDGET: Duration = Duration::from_secs(EXIT_DRAIN_SECS);
    pub const TERMINAL_CLOSE_BUDGET: Duration = Duration::from_secs(TERMINAL_CLOSE_SECS);
    pub const AI_KILL_BUDGET: Duration = Duration::from_secs(AI_KILL_SECS);

    /// How long the worker waits after spawning the four
    /// `tauri::async_runtime::spawn` cleanups (managed processes, error
    /// monitor, Doctor, trigger service) before requesting exit. The old code
    /// spent 1.5 s here on a clock anchored to handler return; this one is
    /// anchored to worker completion and is a component of `MISC_SECS`.
    pub const ASYNC_CLEANUP_GRACE: Duration = Duration::from_secs(1);

    /// Per-kill cap for one shutdown tree kill (the walk's pass budget). The
    /// name predates the in-process kill, when each kill was a `taskkill`
    /// subprocess that could otherwise block forever on `.output()`.
    pub const TASKKILL_TIMEOUT: Duration = Duration::from_secs(2);

    /// Floor under [`TASKKILL_TIMEOUT`] once the budget is nearly spent.
    ///
    /// Every other step degrades gracefully when squeezed to zero — a skipped
    /// thread join or shim sweep costs nothing after `process::exit`. A skipped
    /// kill does not: an orphaned `claude` process tree has no other reaper and
    /// OUTLIVES the runner. At most one kill can overrun the loop's cap by this
    /// much, which sits inside the misc slack.
    pub const TASKKILL_FLOOR: Duration = Duration::from_millis(500);

    /// The whole off-thread teardown sequence, end to end.
    pub const WORKER_BUDGET: Duration = Duration::from_secs(WORKER_SECS);

    /// Slack between "the worker should be done" and "terminate regardless".
    /// Also the worker's own post-`exit(0)` grace, so a worker that runs its
    /// full budget reaches its hard exit at exactly [`FORCE_EXIT_BUDGET`].
    pub const FORCE_EXIT_MARGIN: Duration = Duration::from_secs(FORCE_EXIT_MARGIN_SECS);

    /// The absolute ceiling on close latency, armed at handler entry.
    pub const FORCE_EXIT_BUDGET: Duration =
        Duration::from_secs(WORKER_SECS + FORCE_EXIT_MARGIN_SECS);

    /// A monotonic slice-allocator over [`WORKER_BUDGET`].
    ///
    /// Every bounded step asks for its own maximum and gets `min(max,
    /// whatever is left)`, so no step can borrow from a later one and the sum
    /// can never exceed the total the watchdog was armed with.
    pub struct Budget {
        started: Instant,
        deadline: Instant,
    }

    impl Budget {
        /// Start a budget of `total` from now.
        pub fn start(total: Duration) -> Self {
            let started = Instant::now();
            Self {
                started,
                deadline: started + total,
            }
        }

        /// How long this budget has been running.
        pub fn elapsed(&self) -> Duration {
            self.started.elapsed()
        }

        /// Time left before the total budget is exhausted. Saturates at zero.
        pub fn remaining(&self) -> Duration {
            self.deadline.saturating_duration_since(Instant::now())
        }

        /// `min(max, remaining)` — the slice a step may actually have.
        pub fn slice(&self, max: Duration) -> Duration {
            std::cmp::min(max, self.remaining())
        }

        /// The wall-clock instant a step asking for `max` must stop at.
        pub fn sub_deadline(&self, max: Duration) -> Instant {
            Instant::now() + self.slice(max)
        }

        /// What the steps before the terminals' teardown have left of their
        /// own slices. A wait placed there may use it without taking time from
        /// any later step.
        pub fn spare_before_terminal_close(&self) -> Duration {
            self.remaining()
                .saturating_sub(TERMINAL_CLOSE_BUDGET + AI_KILL_BUDGET)
                .saturating_sub(Duration::from_secs(MISC_SECS))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The whole point of this module is that there is ONE budget whose
        /// parts add up. If someone widens a step's cap without widening the
        /// total, the force-exit watchdog starts truncating that step instead
        /// of backstopping it — which is the pre-existing bug, re-introduced.
        #[test]
        fn budget_components_sum_to_the_worker_budget() {
            let sum = SHUTDOWN_JOIN_BUDGET
                + EXIT_DRAIN_BUDGET
                + TERMINAL_CLOSE_BUDGET
                + AI_KILL_BUDGET
                + Duration::from_secs(MISC_SECS);
            assert_eq!(
                sum, WORKER_BUDGET,
                "shutdown step caps must add up to WORKER_BUDGET exactly"
            );
        }

        /// A wait before the terminals' teardown gets the join and drain slices
        /// at most, and nothing once those are used up.
        #[test]
        fn the_spare_before_the_terminal_close_leaves_every_later_step_its_slice() {
            let fresh = Budget::start(WORKER_BUDGET).spare_before_terminal_close();
            assert!(fresh <= SHUTDOWN_JOIN_BUDGET + EXIT_DRAIN_BUDGET);
            assert!(fresh > EXIT_DRAIN_BUDGET, "{fresh:?}");
            let later_steps = WORKER_BUDGET - SHUTDOWN_JOIN_BUDGET - EXIT_DRAIN_BUDGET;
            let used_up = Budget::start(later_steps).spare_before_terminal_close();
            assert_eq!(used_up, Duration::ZERO);
        }

        /// The async-cleanup grace is spent inside the misc slice, not on top
        /// of it.
        #[test]
        fn async_cleanup_grace_fits_inside_the_misc_budget() {
            assert!(
                ASYNC_CLEANUP_GRACE < Duration::from_secs(MISC_SECS),
                "the async-cleanup grace must leave room for the other misc steps"
            );
        }

        /// The watchdog must be strictly later than the worker's own budget,
        /// or it fires while the worker is still doing legitimate work.
        #[test]
        fn force_exit_budget_is_the_worker_budget_plus_the_margin() {
            assert_eq!(FORCE_EXIT_BUDGET, WORKER_BUDGET + FORCE_EXIT_MARGIN);
            assert!(FORCE_EXIT_BUDGET > WORKER_BUDGET);
        }

        /// A per-`taskkill` cap that exceeded the loop's own cap would let one
        /// stuck kill consume the entire loop; and the floor — which is allowed
        /// to overrun that cap once — must stay small enough to fit in the misc
        /// slack rather than pushing the worker past its total budget.
        #[test]
        fn per_taskkill_timeout_fits_inside_the_ai_kill_budget() {
            assert!(TASKKILL_TIMEOUT < AI_KILL_BUDGET);
            assert!(TASKKILL_FLOOR < TASKKILL_TIMEOUT);
            assert!(
                TASKKILL_FLOOR < Duration::from_secs(MISC_SECS) - ASYNC_CLEANUP_GRACE,
                "the one permitted kill overrun must fit in the unallocated misc slack"
            );
        }

        /// Slices are `min(max, remaining)` and never exceed the total.
        #[test]
        fn slices_never_exceed_the_remaining_budget() {
            let budget = Budget::start(Duration::from_millis(50));
            assert!(budget.slice(Duration::from_secs(30)) <= Duration::from_millis(50));
            std::thread::sleep(Duration::from_millis(80));
            assert_eq!(
                budget.remaining(),
                Duration::ZERO,
                "an exhausted budget must saturate at zero, not wrap"
            );
            assert_eq!(budget.slice(Duration::from_secs(30)), Duration::ZERO);
            assert!(budget.sub_deadline(Duration::from_secs(30)) <= Instant::now());
        }
    }
}

/// Test-only: the shared process-wide env lock, the env-restoring RAII guard
/// and the `isolated_ambient()` fixture for the runner-bin test binary.
///
/// The coord-env helpers this module used to build on them
/// (`NO_SUCH_PROFILE`, `capture_coord_env`, `isolate_coord_env`, and the
/// `isolate_coord_env_pins_every_declared_key` drift guard) are folded into
/// the fixture: `isolated_ambient()` pins the whole `ambient::AMBIENT_ENV_KEYS`
/// surface, and `ambient::tests::isolated_ambient_pins_every_declared_key` is
/// the drift guard generalised to it.
///
/// **The lock and the restore guard are re-exports now, not definitions.** This
/// module used to declare its own on the reasoning that the lib test binary and
/// the runner-bin test binary are separate processes. True of the two BINARIES,
/// false of the two STATICS: this binary links `qontinui_runner_lib`, so a lock
/// declared here and a lock declared in `lib.rs` were two different mutexes in
/// ONE process — and `ambient::test_support::IsolatedAmbient` taking the lib's
/// would have excluded nothing holding this one. `ambient::test_support` owns
/// the single definition. Plan
/// `2026-09-03-runner-tests-read-ambient-machine-state`.
#[cfg(test)]
pub(crate) mod test_env {
    pub(crate) use qontinui_runner_lib::ambient::test_support::*;

    /// Prove the ambient canary is LIVE in this crate root, not just in the
    /// lib's own test binary.
    ///
    /// This is the direct evidence that the exit criterion of plan
    /// `2026-09-03-runner-tests-read-ambient-machine-state` holds where it
    /// matters: the one test Phase 0 measured is a BIN-crate test, and the
    /// canary reaches it through `canary_armed()`'s runtime detection rather
    /// than through a `cfg(test)` that stops at the rlib boundary. If this
    /// test ever stops panicking, the canary has silently gone off in the bin
    /// crate and an unguarded ambient read there is once again a wrong
    /// assertion instead of a named failure.
    ///
    /// Holds [`env_lock`] so the canary's soft process-global allow arm cannot
    /// be satisfied by a sibling test's live fixture: `IsolatedAmbient` holds
    /// that same lock for its whole life.
    /// Deliberately does NOT call `arm_canary()`: the runtime detection is the
    /// thing under test, and pre-arming would make this pass vacuously.
    #[test]
    #[should_panic(expected = "ambient read of")]
    fn ambient_canary_is_live_in_the_runner_bin_test_binary() {
        let _lock = env_lock();
        let _strict = qontinui_runner_lib::ambient::test_support::strict_canary();
        let _ = qontinui_runner_lib::ambient::read_machine_json();
    }

    /// The same reach, in the posture that actually ships: with no strictness
    /// asked for, a bin-crate ambient read is DEFLECTED rather than served the
    /// machine.
    ///
    /// This is the property that makes every other test in this binary
    /// hermetic without being edited — including the ~100 that reach ambient
    /// state incidentally through `coord_mcp`'s `resolve_tenant_pin()`. If it
    /// regresses, those tests silently start reading the developer's box again
    /// and the plan's defect class is back.
    #[test]
    fn bin_crate_unguarded_reads_are_deflected_not_served_the_machine() {
        let _lock = env_lock();
        let doc = qontinui_runner_lib::ambient::read_machine_json();
        assert!(
            !doc.readable && doc.device_id.is_none(),
            "a bin-crate test read the real ~/.qontinui/machine.json"
        );
    }

    /// The arming half of the test above, asserted directly so a failure says
    /// *"the harness detection missed"* rather than *"something did not
    /// panic"*.
    #[test]
    fn ambient_canary_arms_itself_in_this_test_binary() {
        assert!(
            qontinui_runner_lib::ambient::test_support::canary_armed(),
            "the ambient canary must arm itself in a cargo test binary; if this \
             fails, `canary_armed()`'s deps/ detection no longer recognises this \
             harness and every bin-crate ambient read is unguarded again"
        );
    }

    /// One line naming which arm the coord base resolved through, for the
    /// failure message of every test that asserts on `connected_coord_base()`
    /// behind an `isolated_ambient()` fixture.
    ///
    /// `connected_coord_base()` answers `None` from two different arms of
    /// `profiles::classify_connected`: the tier read as something other than
    /// `qontinui_account` (source `DevLocalhostFallback`), or `settings.json`
    /// was unreadable (`UnknownTierProdDefault`). Those point at different
    /// fixes, and the 2026-08-25 flake of
    /// `coord_ws_url_resolves_on_hosted_tier_with_no_profile_coord_url` printed
    /// only `left: None` — naming neither, so it could not be diagnosed then or
    /// since. Plan `2026-08-25-runner-test-suite-env-isolation` Phase 1.
    ///
    /// These are FRESH reads, not the one the assertion made. Take one before
    /// the asserted read and one in the failure message: a persistent misread
    /// shows the same arm twice, a transient race shows the two disagreeing.
    pub(crate) fn coord_base_diagnostic() -> String {
        let (path, path_source) = qontinui_runner_lib::profiles::settings_json_path();
        format!(
            "coord_base_policy={:?} read_runner_tier={:?} settings_json_path={:?} ({:?})",
            qontinui_runner_lib::profiles::coord_base_policy(),
            qontinui_runner_lib::profiles::read_runner_tier(),
            path,
            path_source,
        )
    }
}

/// Marks this bin test binary as a test process at load time, before any test
/// runs, so `auth::AuthManager` never reaches the developer's real OS keychain
/// (Windows Credential Manager, macOS Keychain, Secret Service) from a unit
/// test — whether or not the run set `QONTINUI_DISABLE_KEYCHAIN`. The test
/// below fails if the hook did not run, so a linker that dropped it cannot
/// silently re-open the keychain. Plan
/// `2026-10-05-runner-unit-tests-write-to-the-real-os-keychain`.
#[cfg(test)]
mod bin_keychain_test_guard {
    // While this bin compiles its own `mod auth;`, the test binary holds TWO
    // copies of the marker: this crate's and the linked lib's, which bin code
    // reaches through `qontinui_runner_lib::auth` (e.g. `credential_helper`,
    // `coord_http`). Mark both. Once the bin re-exports the lib's module the
    // two paths name one static and the second call is a no-op.
    #[ctor::ctor]
    unsafe fn deny_os_keychain_in_tests() {
        crate::auth::deny_os_keychain_for_this_test_process();
        qontinui_runner_lib::auth::deny_os_keychain_for_this_test_process();
    }

    #[test]
    fn this_test_binary_is_marked_before_any_test_runs() {
        assert!(
            crate::auth::os_keychain_denied_for_this_test_process(),
            "the load-time hook did not run: AuthManager could reach the real OS keychain"
        );
        assert!(
            qontinui_runner_lib::auth::os_keychain_denied_for_this_test_process(),
            "the linked lib's AuthManager is not marked: bin code reaching it could hit the keychain"
        );
    }
}

/// Test-only: the scripted loopback coord double and the fixture that
/// satisfies every fleet publisher's prerequisites against it.
#[cfg(test)]
pub(crate) mod test_coord;

use commands::AppState;
use display::profiles::ActionLogProfile;
use display::DisplayProcessor;
use doctor::{start_doctor_async, DoctorConfig};
use error_monitor::{start_error_monitor_async, ErrorMonitorConfig};
use logging::{init_logging, setup_panic_handler, LoggingConfig};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
// Re-exported into this crate root so the bin's loop entry points spell
// `crate::worker_supervisor::spawn_supervised*` like the lib's do, against the
// SAME process-wide registry `/health` renders.
use qontinui_runner_lib::worker_supervisor;
use std::sync::atomic::{AtomicBool, AtomicU16};
use std::sync::{Arc, Mutex};
use storage::LocalStorage;
use tauri::Manager;
use tiered_info::RunRecordingHandler;
use tokio::sync::Mutex as TokioMutex;
use tracing::{error, info, warn};
use video_recorder::VideoRecordingService;

/// Emit one `session-bound` frontend event per [`ReconcileAction::Bind`] a
/// reconcile pass produced, so the hosting tab can stamp its `claudeSessionId`
/// (flipping the durability marker from "ephemeral" to durable) without waiting
/// for a restart. Fire-and-forget: an emit failure is logged and never affects
/// the registry writes, which happened before the pass returned.
fn emit_session_bound(handle: &tauri::AppHandle, actions: &[session::reconcile::ReconcileAction]) {
    emit_session_bound_payloads(handle, session::reconcile::session_bound_payloads(actions));
}

/// Emit already-built `session-bound` payloads (the binds', the config-dir
/// repairs' and the resume adoptions'). One emitter, so both log a failed emit the same way.
fn emit_session_bound_payloads(
    handle: &tauri::AppHandle,
    payloads: Vec<session::reconcile::SessionBoundPayload>,
) {
    use tauri::Emitter;
    for payload in payloads {
        if let Err(e) = handle.emit(session::reconcile::SESSION_BOUND_EVENT, payload.clone()) {
            warn!(
                terminal = %payload.terminal_id,
                session = %payload.session_id,
                error = %e,
                "session-bound emit failed (tab stamp skipped; registry already durable)"
            );
        }
    }
}

/// A structurally unreachable DSN for the degraded pool.
///
/// `PgDb::new_degraded` still has to BUILD a deadpool pool, which means parsing
/// a DSN — but on the path that needs it the bundled cluster failed to start,
/// so there is no real URL to hand it. Port 1 on loopback is well-formed and
/// cannot be a PostgreSQL cluster, which is the property we want: the pool
/// exists so DB-backed routes return a clean 503, and it must never
/// accidentally succeed against something else on the box. Before P4 this slot
/// held the profile-resolved external URL, which on a dev machine could and did
/// point at an unrelated project's container on :5432.
const DEGRADED_PLACEHOLDER_DSN: &str = "postgresql://qontinui@127.0.0.1:1/qontinui_db";

/// Boot the bundled embedded PostgreSQL and return a `PgDb` for it, degrading
/// to a 503-serving pool if it cannot be started or connected to.
///
/// One of the two ways the runner acquires a database (see [`select_db_arm`]);
/// reached when no `database_url` is configured, or when
/// `QONTINUI_FORCE_EMBEDDED_PG` is set. The hardcoded `localhost:5432` default
/// that used to stand behind the other arm stays deleted — an unconfigured box
/// boots the bundled cluster rather than guessing at a port.
#[expect(
    clippy::disallowed_types,
    reason = "borrows the process-lived APP_RUNTIME during synchronous boot, predates the disallowed_types gate — migrate to a tokio::runtime::Handle; plan 2026-09-12-residual-work-from-the-april-2026-plan-audit"
)]
fn boot_embedded_pg(rt: &tokio::runtime::Runtime) -> Arc<crate::database::pg::PgDb> {
    boot_stage::stamp(boot_stage::BootStage::EmbeddedPostgresBootstrap);
    // Honours `QONTINUI_EMBEDDED_PG_DIR` (blank ⇒ unset), falling back to the
    // machine-shared default. A temp/test runner sets it and gets a cluster of
    // its own — install dir, data dir, password file and attach probe all hang
    // off this one path — instead of provisioning or ATTACHING to the
    // operator's. See `embedded_pg::EMBEDDED_PG_DIR_ENV`.
    let data_root = crate::embedded_pg::data_root();
    crate::embedded_pg::set_data_root(&data_root);
    info!(
        "Embedded PostgreSQL data root: {} ({})",
        data_root.display(),
        if std::env::var(crate::embedded_pg::EMBEDDED_PG_DIR_ENV)
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
        {
            "isolated via QONTINUI_EMBEDDED_PG_DIR"
        } else {
            "machine-shared default"
        }
    );

    let degrade = |reason: String, pg_url: &str| {
        error!("{reason} Booting degraded — DB-backed routes return 503.");
        let pg = Arc::new(
            crate::database::pg::PgDb::new_degraded(pg_url)
                .expect("degraded PG pool construction failed"),
        );
        crate::database::pg::PgDb::set_global(pg.clone());
        // Overwrites whatever `store_handle` recorded: on the connect-failure
        // path below the cluster may well be up, but this process has no
        // usable database, and `/health` must say so.
        crate::embedded_pg::set_db_arm(crate::embedded_pg::DbArm::Degraded);
        pg
    };

    match rt.block_on(crate::embedded_pg::bootstrap(data_root, "qontinui_db")) {
        Ok(managed) => {
            let url = managed.url.clone();
            crate::embedded_pg::store_handle(managed.handle);
            match rt.block_on(crate::database::pg::PgDb::new(&url)) {
                Ok(pg) => {
                    info!("Connected to embedded PostgreSQL (standalone mode)");
                    let pg = Arc::new(pg);
                    crate::database::pg::PgDb::set_global(pg.clone());
                    pg
                }
                Err(conn_err) => degrade(
                    format!("Embedded PostgreSQL started but connection failed: {conn_err}."),
                    &url,
                ),
            }
        }
        Err(boot_err) => degrade(
            format!("Failed to start bundled embedded PostgreSQL: {boot_err}."),
            DEGRADED_PLACEHOLDER_DSN,
        ),
    }
}

/// The `paths.plans_dir` door the `harness` capture section reads through
/// (`env_agent::collectors::publish_plans_dir`). Re-reads the setting on every
/// call — the same per-call contract as the adapter's `PathReader`, the
/// session launcher and the plan-library door — and resolves it through the
/// adapter's own `resolve_plans_dir`, so "blank counts as unset" holds here
/// exactly as it does on the scan. A `fn` pointer rather than a closure
/// because the door type is `fn() -> Option<String>`.
///
/// **It resolves the DEVICE DEFAULT, permanently and on purpose — never a
/// `plans_dir_by_tenant` entry.** This feeds a device-wide telemetry capture,
/// which has no acting tenant: keying it by one would make the published value
/// depend on whichever tenant asked last, so the capture would report a
/// directory no reader could attribute. The per-tenant rung belongs on the
/// surfaces that DO have an acting tenant — the session launch and the settings
/// view — and the confinement union belongs on the plan-library write door.
fn runner_plans_dir_setting() -> Option<String> {
    let paths = crate::config_facade::get_setting::<crate::settings::PathSettings>();
    qontinui_runner_lib::plan_workunit_adapter::resolve_plans_dir(
        paths.plans_dir,
        &paths.plans_dir_by_tenant,
        None,
    )
}

/// The env collector's account-selection door: the effective mode and the
/// input that decided it, as wire strings. Re-resolved per call, so a fleet
/// policy change or a pin edit reaches the next capture.
///
/// The source reads `unknown` (the mode is still what applies right now)
/// until coord has answered the fleet-policy domain in this process: a
/// capture taken before the poller's first answer would otherwise report
/// `local` on a machine the fleet is about to override. A PINNED machine is
/// `pinned` regardless — the fleet's answer cannot change that.
fn runner_effective_account_selection() -> (&'static str, &'static str) {
    // Flag FIRST (Acquire), value second: the poller stores the fleet value
    // and THEN raises the flag (Release), so reading in this order can never
    // pair a raised flag with the pre-answer `None` (which would report
    // `local` on a fleet-managed machine).
    let answered = crate::mcp::fleet_policy_poller::account_selection_answered();
    let (mode, source) = crate::claude_accounts::effective_selection();
    (
        mode.as_str(),
        crate::claude_accounts::reported_selection_source(source, answered),
    )
}

/// Parse a boolean env lever the way the rest of the boot path does.
fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false)
}

/// Choose and open this runner's database.
///
/// Two arms, and which one is taken is decided by CONFIGURATION rather than by
/// what happens to be listening on a port:
///
/// * **External** — the resolved profile carries a `database_url` (or
///   `RUNNER_DATABASE_URL` is set). The runner connects to exactly that and
///   fails fast if it cannot: an explicitly configured database means the
///   operator meant *that* database, and silently substituting a different one
///   is the ambiguity this whole area exists to prevent.
/// * **Embedded** — no `database_url` is configured. The runner boots its
///   bundled cluster, which is the shipped end-user shape.
///
/// The old implicit selection — try `:5432`, fall back to embedded when the
/// connect fails — is NOT restored. That is what made the answering database
/// depend on whether an unrelated project's container happened to be running,
/// and it is the defect P4 correctly identified. What is restored is the
/// EXPLICIT choice, plus the two levers that make each arm reachable on a box
/// configured for the other.
///
/// Levers (dev/CI only; an end user sets neither):
///
/// * `QONTINUI_FORCE_EMBEDDED_PG` — take the embedded arm even though a
///   `database_url` is configured. Without it the embedded arm is unreachable
///   on any box pointed at the canonical stack, which made the bundled cluster
///   untestable exactly where it is developed. That is how it shipped able to
///   brick every standalone install on second launch (`12ef54140`) and, later,
///   unable to run two runners at once at all. Proving a second runner attaches
///   to the primary's cluster requires putting both on embedded on a dev box.
/// * `QONTINUI_DISABLE_EMBEDDED_PG` — never boot the bundled cluster. With no
///   `database_url` configured this leaves the runner with no database, which
///   degrades rather than panics.
///
/// Setting both is a contradiction and panics: silently picking a winner would
/// leave the operator debugging the wrong database, which is the exact class of
/// undiagnosable failure this module exists to stop.
#[expect(
    clippy::disallowed_types,
    reason = "borrows the process-lived APP_RUNTIME during synchronous boot, predates the disallowed_types gate — migrate to a tokio::runtime::Handle; plan 2026-09-12-residual-work-from-the-april-2026-plan-audit"
)]
fn select_db_arm(
    rt: &tokio::runtime::Runtime,
    profile: &qontinui_runner_lib::profiles::ResolvedProfile,
) -> Arc<crate::database::pg::PgDb> {
    let force_embedded = env_flag("QONTINUI_FORCE_EMBEDDED_PG");
    let disable_embedded = env_flag("QONTINUI_DISABLE_EMBEDDED_PG");
    if force_embedded && disable_embedded {
        panic!(
            "QONTINUI_FORCE_EMBEDDED_PG and QONTINUI_DISABLE_EMBEDDED_PG are both set -- \
             they are contradictory; unset one"
        );
    }

    let configured = profile.database_url.as_deref();

    if force_embedded {
        match configured {
            Some(url) => warn!(
                "QONTINUI_FORCE_EMBEDDED_PG is set -- using the bundled embedded PostgreSQL \
                 and NOT the profile-resolved URL ({}).",
                // Redacted: a profile DSN routinely carries a password, and
                // runner logs are routinely pasted into issues and shipped to
                // the log directory. The host/port is the diagnostic part.
                qontinui_runner_lib::profiles::redact_dsn_password(url)
            ),
            None => info!(
                "QONTINUI_FORCE_EMBEDDED_PG is set (no database_url configured anyway) -- \
                 using the bundled embedded PostgreSQL."
            ),
        }
        return boot_embedded_pg(rt);
    }

    let Some(pg_url) = configured else {
        if disable_embedded {
            // No external database configured and the bundled one is refused.
            // There is nothing left to open, so degrade rather than panic:
            // `pg_guard` turns DB-backed routes into a clean 503 and the rest
            // of the runner still boots.
            error!(
                "No database_url is configured and QONTINUI_DISABLE_EMBEDDED_PG is set -- \
                 this runner has no database. Booting degraded; DB-backed routes return 503."
            );
            let pg = Arc::new(
                crate::database::pg::PgDb::new_degraded(DEGRADED_PLACEHOLDER_DSN)
                    .expect("degraded PG pool construction must not fail on a static DSN"),
            );
            crate::database::pg::PgDb::set_global(pg.clone());
            crate::embedded_pg::set_db_arm(crate::embedded_pg::DbArm::Degraded);
            return pg;
        }
        info!(
            "No database_url configured for profile '{}' -- booting the bundled embedded \
             PostgreSQL.",
            profile.source
        );
        return boot_embedded_pg(rt);
    };

    boot_stage::stamp(boot_stage::BootStage::ConfiguredPostgresConnect);
    info!(
        "Connecting to the configured PostgreSQL via profile '{}'",
        profile.source
    );
    match rt.block_on(crate::database::pg::PgDb::new(pg_url)) {
        Ok(pg) => {
            info!("PostgreSQL connected successfully");
            let pg = Arc::new(pg);
            crate::database::pg::PgDb::set_global(pg.clone());
            crate::embedded_pg::set_db_arm(crate::embedded_pg::DbArm::External);
            pg
        }
        Err(e) => {
            // The runner normally HARD-PANICS here so a misconfigured
            // production runner surfaces the broken DB immediately rather than
            // running against something else. `QONTINUI_ALLOW_NO_DB` opts into
            // a degraded boot instead (CI contract smoke, offline demos, fast
            // local UI iteration, riding out a transient PG blip).
            //
            // Note what is deliberately NOT here: falling back to the embedded
            // cluster. A configured database that is unreachable is an error to
            // surface, not a reason to silently use a different one.
            if env_flag("QONTINUI_ALLOW_NO_DB") {
                warn!(
                    "PostgreSQL connection failed: {}. QONTINUI_ALLOW_NO_DB is set -- \
                     booting DEGRADED: DB-backed routes return 503 until PG is reachable. \
                     DO NOT use this mode in production.",
                    e
                );
                match crate::database::pg::PgDb::new_degraded(pg_url) {
                    Ok(pg) => {
                        let pg = Arc::new(pg);
                        crate::database::pg::PgDb::set_global(pg.clone());
                        crate::embedded_pg::set_db_arm(crate::embedded_pg::DbArm::Degraded);
                        pg
                    }
                    Err(build_err) => {
                        // Even building the pool failed -- a genuine config
                        // error (unparseable URL), not mere unreachability.
                        // Fail fast regardless of the degraded flag.
                        error!(
                            "Degraded boot requested but PG pool could not be built: {}",
                            build_err
                        );
                        panic!("PostgreSQL pool construction failed -- {}", build_err);
                    }
                }
            } else {
                error!("PostgreSQL connection failed: {}", e);
                panic!(
                    "PostgreSQL connection failed -- {}. Set QONTINUI_ALLOW_NO_DB=1 to boot \
                     degraded, or QONTINUI_FORCE_EMBEDDED_PG=1 to use the bundled cluster.",
                    e
                );
            }
        }
    }
}

// ===========================================================================
// The headless capability-manifest door — plan
// `2026-08-31-published-build-parity-check`, Phase 4.
// ===========================================================================

/// Which form the `--capability-manifest*` flags asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManifestMode {
    /// `--capability-manifest` — the copy-pasteable text report.
    Text,
    /// `--capability-manifest --json` — Phase 5's comparator input.
    Json,
    /// `--capability-manifest-doc` — the GENERATED roster checked in at
    /// `docs/runner-capabilities.md`. A pure function of `CAPABILITY_SPECS`
    /// and `Rung::ALL`, carrying no runtime value, which is what lets the test
    /// `the_checked_in_capability_doc_matches_a_fresh_render` gate it.
    Doc,
}

/// Match argv against the manifest flags. A bare `String` match on `argv[1]`
/// and nothing more — **deliberately not a second `clap` parser**. The runner
/// binary is an app, not a CLI, and `profile_cli`'s allow-list exists for the
/// same reason: a normal GUI launch (no args) and a `qontinui://…` deep-link
/// launch must fall straight through to Tauri.
fn manifest_mode(args: &[String]) -> Option<ManifestMode> {
    match args.get(1).map(String::as_str) {
        Some("--capability-manifest-doc") => Some(ManifestMode::Doc),
        Some("--capability-manifest") => {
            if args[2..].iter().any(|a| a == "--json") {
                Some(ManifestMode::Json)
            } else {
                Some(ManifestMode::Text)
            }
        }
        _ => None,
    }
}

/// Render one mode. Split out so a test can assert the JSON door emits exactly
/// `render_manifest_json`'s bytes and the doc door exactly
/// `render_manifest_doc`'s — one renderer per form, never a second spelling of
/// the same output.
///
/// [`ManifestMode::Doc`] **ignores `manifest` entirely**, and that is the point:
/// the generated roster is a pure function of `CAPABILITY_SPECS` and
/// `Rung::ALL`, so it is identical on every machine for a given commit. A doc
/// that read one runtime value could never be gated by a freshness workflow.
fn render_manifest_mode(
    mode: ManifestMode,
    manifest: &capability_manifest::CapabilityManifest,
) -> String {
    match mode {
        ManifestMode::Text => manifest.render(),
        ManifestMode::Json => capability_manifest::render_manifest_json(manifest),
        ManifestMode::Doc => capability_manifest::render_manifest_doc(),
    }
}

/// The pre-GUI capability-manifest door: **what can this binary actually DO
/// here, and which rung answered for each capability?**
///
/// Returns `Some(exit_code)` when argv named one of the manifest flags (the
/// caller `std::process::exit`s), or `None` for a normal GUI / deep-link
/// launch. `Option<u8>` rather than `ExitCode` to match
/// [`qontinui_runner_lib::profile_cli::try_run_cli`], the precedent this sits
/// beside at the top of [`main`] — before the panic hook, before DPI awareness
/// and before the single-instance plugin registers, so a manifest invocation is
/// never forwarded into a running GUI.
///
/// # Why the exit code is always 0
///
/// This door REPORTS; it does not judge. A manifest full of `unresolved` rows
/// on a published install may be entirely correct for that machine, and it is
/// Phase 5's comparator — diffing two manifests — that decides whether a
/// difference is a defect. A non-zero exit here would make every consumer
/// (including the freshness workflow) treat an honest report as a failure.
///
/// The doc mode writes to stdout with no BOM, which is what lets
/// `qontinui-runner --capability-manifest-doc > docs/runner-capabilities.md`
/// produce bytes identical to the checked-in file **from bash**. From
/// PowerShell, `>` writes UTF-16 or a BOM; the generated banner says so.
fn try_headless_manifest() -> Option<u8> {
    let args: Vec<String> = std::env::args().collect();
    let mode = manifest_mode(&args)?;
    let manifest =
        capability_manifest::build_manifest(&capability_manifest::ManifestInputs::observed_here());
    print!("{}", render_manifest_mode(mode, &manifest));
    // Flush explicitly: `std::process::exit` in the caller does NOT run
    // stdout's destructor, so a buffered report can be truncated on the way
    // out — and a report that silently loses its tail is worse than none.
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    Some(0)
}

#[cfg(test)]
mod headless_manifest_tests {
    use super::*;

    fn argv(rest: &[&str]) -> Vec<String> {
        std::iter::once("qontinui-runner".to_string())
            .chain(rest.iter().map(|s| (*s).to_string()))
            .collect()
    }

    /// **The gate on the door's narrowness.** The branch fires on the manifest
    /// flags and on nothing else — in particular not on a bare GUI launch and
    /// not on a `qontinui://` deep link, either of which diverting would mean
    /// the app never starts.
    #[test]
    fn the_argv_branch_fires_only_on_the_manifest_flags() {
        assert_eq!(
            manifest_mode(&argv(&["--capability-manifest"])),
            Some(ManifestMode::Text)
        );
        assert_eq!(
            manifest_mode(&argv(&["--capability-manifest", "--json"])),
            Some(ManifestMode::Json)
        );
        assert_eq!(
            manifest_mode(&argv(&["--capability-manifest-doc"])),
            Some(ManifestMode::Doc)
        );

        // A normal launch: no args at all.
        assert_eq!(manifest_mode(&argv(&[])), None);
        // A deep-link launch — the single-instance / deep-link plugins hand the
        // URL in as argv[1]. Diverting here would swallow every `qontinui://`
        // wake.
        assert_eq!(
            manifest_mode(&argv(&["qontinui://wake?intent=abc&task_id=1"])),
            None
        );
        assert_eq!(manifest_mode(&argv(&["qontinui://open"])), None);
        // The sibling CLI door still owns its own subcommand.
        assert_eq!(manifest_mode(&argv(&["env", "show"])), None);
        // Nothing that merely mentions the flag later in argv diverts.
        assert_eq!(manifest_mode(&argv(&["--json"])), None);
        assert_eq!(
            manifest_mode(&argv(&["qontinui://wake", "--capability-manifest"])),
            None
        );
    }

    /// Each door emits the module's own renderer verbatim — no second spelling
    /// of the same output, so the HTTP door, the CLI door and Phase 5's
    /// comparator input cannot drift apart.
    #[test]
    fn each_door_emits_its_modules_own_renderer() {
        let manifest = capability_manifest::build_manifest(
            &capability_manifest::ManifestInputs::for_this_build(),
        );
        assert_eq!(
            render_manifest_mode(ManifestMode::Text, &manifest),
            manifest.render()
        );
        assert_eq!(
            render_manifest_mode(ManifestMode::Json, &manifest),
            capability_manifest::render_manifest_json(&manifest)
        );
        assert_eq!(
            render_manifest_mode(ManifestMode::Doc, &manifest),
            capability_manifest::render_manifest_doc()
        );

        // The JSON door's shape, asserted rather than assumed: it parses, and
        // it carries one row per capability keyed by wire strings.
        let parsed: serde_json::Value =
            serde_json::from_str(&render_manifest_mode(ManifestMode::Json, &manifest))
                .expect("the --json door emits valid JSON");
        assert_eq!(
            parsed["schema_version"],
            capability_manifest::SCHEMA_VERSION
        );
        assert_eq!(
            parsed["rows"].as_array().map(Vec::len),
            Some(capability_manifest::CAPABILITY_SPECS.len())
        );
        for row in parsed["rows"].as_array().expect("rows array") {
            let rung = row["rung"].as_str().expect("rung is a wire string");
            assert!(
                capability_manifest::Rung::ALL
                    .iter()
                    .any(|r| r.wire() == rung),
                "row {row} carries a rung outside the vocabulary"
            );
        }
    }

    /// **The freshness gate's local twin.** The checked-in
    /// `docs/runner-capabilities.md` must equal a fresh `render_manifest_doc()`
    /// byte for byte, so a `CapabilitySpec` row added without regenerating the
    /// doc fails here as well as in CI.
    ///
    /// Reads through `CARGO_MANIFEST_DIR` — correct for a TEST (it names the
    /// tree this test was compiled from, which is the tree holding the doc) and
    /// the same door `build_drift` uses to find the repo root.
    #[test]
    /// **This test IS the capability-doc freshness gate.** There is deliberately
    /// no separate `capability-manifest-fresh.yml` workflow: one existed, and it
    /// regenerated the doc with `cargo run --bin qontinui-runner`, i.e. it built
    /// the ENTIRE Tauri app a second time purely to print a document. On
    /// `ubuntu-latest` that job was killed with exit 143 (SIGTERM) at 10-14
    /// minutes on every run, while `ci.yml`'s `test` job — which carries
    /// `timeout-minutes: 150` and the pagefile/swap provisioning this crate's
    /// codegen needs — compiles the same crate and passes.
    ///
    /// So the assertion lives here, in the suite that is actually provisioned to
    /// run it. `render_manifest_doc()` is a pure function of `CAPABILITY_SPECS`
    /// and `Rung::ALL` and carries no runtime identity (see
    /// `manifest_doc_is_byte_stable_and_carries_no_runtime_value`), which is what
    /// makes a plain equality check against the checked-in bytes sound.
    fn the_checked_in_capability_doc_matches_a_fresh_render() {
        let doc_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("docs")
            .join("runner-capabilities.md");
        let on_disk = std::fs::read_to_string(&doc_path).unwrap_or_else(|e| {
            panic!(
                "docs/runner-capabilities.md is GENERATED and checked in; \
                 could not read {}: {e}. Regenerate with \
                 `cargo run --bin qontinui-runner -- --capability-manifest-doc > \
                 docs/runner-capabilities.md`",
                doc_path.display()
            )
        });
        // Normalise line endings only. A checkout with `core.autocrlf` on
        // rewrites the working-tree copy to CRLF, which is a git setting rather
        // than doc staleness; every other byte must match exactly.
        assert_eq!(
            on_disk.replace("\r\n", "\n"),
            capability_manifest::render_manifest_doc(),
            "docs/runner-capabilities.md is stale — regenerate with \
             `cargo run --bin qontinui-runner -- --capability-manifest-doc > \
             docs/runner-capabilities.md` and commit"
        );
    }
}

// ---------------------------------------------------------------------------
// The application tokio runtime (plan
// `2026-09-18-the-runner-thread-pressure-guard-is-a-latch-not-back-pressure`).
// ---------------------------------------------------------------------------

/// The application runtime, installed into Tauri's global slot as the LAST
/// thing [`main`] does before `run_app`, so Tauri never builds its own.
///
/// "Last, not first" is load-bearing and is argued at the call site: the CLI
/// doors above it `process::exit`, so installing earlier would build a
/// multi-worker runtime for `--capability-manifest` and then throw it away.
///
/// Process-lived by construction. `tauri::async_runtime::set`'s own doc says
/// *"you cannot drop the underlying `TokioRuntime`"*, and a `OnceLock` that
/// lives for the program gives exactly that with no `Box::leak` and no
/// `'static` transmute. It is filled ONLY after `set` has succeeded, so a
/// runtime we could not install is dropped rather than left running
/// [`app_runtime_worker_threads`] idle workers nobody can reach.
#[expect(
    clippy::disallowed_types,
    reason = "process-lived OnceLock static, never dropped, so outside the drop-from-async panic class; plan 2026-09-12-residual-work-from-the-april-2026-plan-audit"
)]
static APP_RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();

/// The cap on the application runtime's worker count.
///
/// ## What it is capping
///
/// `tauri::async_runtime::default_runtime()` (tauri 2.12.5
/// `src/async_runtime.rs:243-250`) builds the app's
/// global runtime as `tokio::runtime::Runtime::new()`, which takes EVERY tokio
/// default: one worker per CPU, and the thread name `tokio-rt-worker`. Tokio's
/// BLOCKING POOL takes the same name (`runtime/blocking/pool.rs` names each
/// thread from the builder's `thread_name`), and this binary has ~400
/// `spawn_blocking` / `spawn_blocking_tracked` call sites feeding it.
///
/// Measured on the 48-core Linux dev box 2026-09-18, ~96.6 h uptime: **277 of
/// 424 threads** were `tokio-rt-worker`, against **22** session-attributable
/// ones. Clustering them by `starttime` gives one cluster of 50 at boot and
/// ~227 created later and never retired.
///
/// **How much of that is THIS runtime is not yet known, and this constant does
/// not claim it.** The boot cluster is consistent with 48 default workers, but
/// the runner builds ~10 other current-thread runtimes in shipped code
/// (`pg-boot-rt`, `online-learn-rt`, `fleet-hb-rt`, `cognito-rt`, `pg-stop-rt`,
/// `envagent-rt`, `agentcmd-rt`, `pair-rt` — all named in the same change) and
/// each carries its OWN blocking pool that tokio also names `tokio-rt-worker`.
/// Naming every one of them is what turns the attribution from an argument into
/// a measurement: after this change, a thread still called `tokio-rt-worker` is
/// a runtime this repo did not build.
///
/// ## Why 16, and why not 2-4
///
/// This is not an auxiliary runtime. `fleet-pub-rt` (1 worker) and `mcp-api-rt`
/// (`mcp_api::serve::API_RUNTIME_WORKER_THREADS` = 4) each serve one subsystem and
/// are sized for it. This one serves every Tauri IPC command and every
/// `tauri::async_runtime::spawn` in the process — and `serve_on_dedicated_runtime`
/// exists precisely BECAUSE this runtime has a history of being wedged by a
/// blocking handler. Capping it at 2-4 would make that wedge cheaper to reach,
/// which is the opposite of the intent.
///
/// 16 is chosen so that:
/// - every fleet box with 16 or fewer cores is UNCHANGED — this is a cap, not a
///   resize, and it is not a behaviour change for them;
/// - the worker count stops scaling with `num_cpus`, which is the actual defect;
/// - one blocked worker still leaves 15 driving the runtime.
const APP_RUNTIME_WORKER_THREADS_MAX: usize = 16;

/// The env override for [`APP_RUNTIME_WORKER_THREADS_MAX`].
const APP_RUNTIME_WORKER_THREADS_ENV: &str = "QONTINUI_APP_RUNTIME_WORKER_THREADS";

/// The largest worker count the env override may ask for.
///
/// The override exists to be an ESCAPE HATCH in both directions, so it is
/// deliberately allowed past [`APP_RUNTIME_WORKER_THREADS_MAX`] — that is how a
/// box rolls this change back without a rebuild. But it is a thread count in the
/// binary whose entire purpose here is to stop a thread count scaling without a
/// bound, and tokio's builder only asserts `> 0` (`worker_threads` panics on
/// zero and accepts anything else), so a typo'd extra zero would spawn 100 000
/// threads unchallenged. 1024 is far above any deliberate setting on any fleet
/// box and far below a value that could be meant.
const APP_RUNTIME_WORKER_THREADS_OVERRIDE_MAX: usize = 1024;

/// How many workers the application runtime gets on THIS machine.
///
/// `min(available_parallelism, 16)`, or the env override when it names a usable
/// number. A value that does not parse, or `0`, is IGNORED with a warning
/// rather than silently becoming a runtime nobody can schedule on — a zero
/// worker count is not a stricter setting, it is a dead process.
///
/// Resolved ONCE, on first call, and memoised: `install_app_runtime` is the
/// first caller, so the cached value is by construction the count the runtime
/// was actually built with, and every later reader — `resource_guard`'s
/// idle-pool grading among them, polled many times a second under a
/// continuation burst — gets that same number without re-reading the env or
/// re-warning about a malformed override on every call. A later `set_var` on
/// this process cannot move it, which is correct: the runtime did not move.
pub(crate) fn app_runtime_worker_threads() -> usize {
    static RESOLVED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *RESOLVED.get_or_init(|| {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(APP_RUNTIME_WORKER_THREADS_MAX);
        let raw = std::env::var(APP_RUNTIME_WORKER_THREADS_ENV).ok();
        resolve_app_runtime_workers(cpus, raw.as_deref())
    })
}

/// The arithmetic of [`app_runtime_worker_threads`], PURE, so it can be tested
/// without an env var and without a particular CPU count.
///
/// The env read and the `available_parallelism` call are the only impure parts
/// and they stay in the caller — the same split `resource_guard` uses to keep
/// `merge_thread_ceilings` testable.
fn resolve_app_runtime_workers(cpus: usize, override_raw: Option<&str>) -> usize {
    // `available_parallelism` cannot return 0, but a future caller could pass
    // one; a zero-worker runtime is not a stricter setting, it is a process
    // nothing can be scheduled on.
    let derived = cpus.clamp(1, APP_RUNTIME_WORKER_THREADS_MAX);
    match override_raw {
        None => derived,
        Some(raw) => match raw.trim().parse::<usize>() {
            Ok(n) if n > APP_RUNTIME_WORKER_THREADS_OVERRIDE_MAX => {
                eprintln!(
                    "app runtime: {APP_RUNTIME_WORKER_THREADS_ENV}={raw:?} is above the \
                     {APP_RUNTIME_WORKER_THREADS_OVERRIDE_MAX}-worker override ceiling — \
                     clamping to it. A value this large is a typo, not a setting."
                );
                APP_RUNTIME_WORKER_THREADS_OVERRIDE_MAX
            }
            Ok(n) if n > 0 => n,
            // A value too large for `usize` also lands here, because
            // `parse::<usize>` reports overflow as `Err` and cannot be told
            // apart from a malformed one by the error's kind on stable. It is
            // called out rather than described as "not a positive integer",
            // which it plainly is: the clamp above exists to catch a typo'd
            // extra zero, so the typo with the MOST extra zeros must not be
            // the one that gets the wrong explanation.
            _ => {
                eprintln!(
                    "app runtime: {APP_RUNTIME_WORKER_THREADS_ENV}={raw:?} is not a usable \
                     worker count (not a positive integer, or too large to represent) — \
                     ignoring it and using {derived} workers."
                );
                derived
            }
        },
    }
}

#[cfg(test)]
mod app_runtime_tests {
    use super::*;

    /// The cap is a CAP: a box with fewer cores than the ceiling is unchanged,
    /// which is what makes this not a behaviour change for most of the fleet.
    #[test]
    fn a_small_box_is_unchanged_and_a_big_one_is_capped() {
        assert_eq!(resolve_app_runtime_workers(1, None), 1);
        assert_eq!(resolve_app_runtime_workers(4, None), 4);
        assert_eq!(
            resolve_app_runtime_workers(APP_RUNTIME_WORKER_THREADS_MAX, None),
            APP_RUNTIME_WORKER_THREADS_MAX
        );
        assert_eq!(
            resolve_app_runtime_workers(48, None),
            APP_RUNTIME_WORKER_THREADS_MAX,
            "the 48-core box that idled at 424 threads must stop scaling with num_cpus"
        );
        assert_eq!(
            resolve_app_runtime_workers(256, None),
            APP_RUNTIME_WORKER_THREADS_MAX
        );
    }

    /// An explicit override wins in BOTH directions — this is an operator
    /// escape hatch, not a second cap. That is what makes the change reversible
    /// per box without a rebuild.
    #[test]
    fn an_explicit_override_wins_in_both_directions() {
        assert_eq!(resolve_app_runtime_workers(48, Some("2")), 2);
        assert_eq!(resolve_app_runtime_workers(4, Some("64")), 64);
        assert_eq!(resolve_app_runtime_workers(48, Some("  8  ")), 8);
    }

    /// ...but it is still BOUNDED. An escape hatch that honours a typo'd extra
    /// zero would spawn 100 000 threads in the binary whose whole point here is
    /// that a thread count must not scale without a bound. tokio's builder
    /// asserts only `> 0`, so nothing downstream would catch it.
    #[test]
    fn an_absurd_override_is_clamped_rather_than_honoured() {
        assert_eq!(
            resolve_app_runtime_workers(4, Some("100000")),
            APP_RUNTIME_WORKER_THREADS_OVERRIDE_MAX
        );
        // Just above the ceiling clamps; just below is honoured verbatim.
        assert_eq!(
            resolve_app_runtime_workers(4, Some("1025")),
            APP_RUNTIME_WORKER_THREADS_OVERRIDE_MAX
        );
        assert_eq!(resolve_app_runtime_workers(4, Some("1023")), 1023);

        // The boundary VALUE is deliberately not asserted as evidence of which
        // comparison is used, because it cannot be: honouring 1024 verbatim and
        // clamping it both return 1024, so `>` and `>=` are indistinguishable
        // here by return value. An assertion at 1024 would read as a boundary
        // test and prove nothing — exactly the vacuous shape
        // `a_useless_override_is_ignored_rather_than_honoured` below was
        // rewritten to remove. It is asserted only as a REGRESSION on the
        // value, with no claim about the comparison.
        assert_eq!(
            resolve_app_runtime_workers(4, Some("1024")),
            APP_RUNTIME_WORKER_THREADS_OVERRIDE_MAX
        );
    }

    /// A malformed or zero override is IGNORED, never honoured. A zero-worker
    /// runtime is not a stricter setting; it is a process nothing runs on, and
    /// silently accepting one would turn a typo into a dead runner.
    #[test]
    fn a_useless_override_is_ignored_rather_than_honoured() {
        // 4 cores, NOT 48: on a 48-core box `derived` equals
        // `APP_RUNTIME_WORKER_THREADS_MAX`, so asserting against the constant
        // could not tell "fell back to the derived count" — which is what this
        // test claims — from "returned the cap". At 4 they differ.
        assert_ne!(4, APP_RUNTIME_WORKER_THREADS_MAX);
        for raw in ["0", "", "   ", "-1", "sixteen", "4.5", "1e3"] {
            assert_eq!(
                resolve_app_runtime_workers(4, Some(raw)),
                4,
                "override {raw:?} must fall back to the DERIVED count, not be \
                 honoured and not be silently replaced by the cap"
            );
        }
    }

    /// A zero CPU count can never come from `available_parallelism`, but the
    /// pure function must still never author a zero-worker runtime.
    #[test]
    fn zero_cpus_never_produces_a_zero_worker_runtime() {
        assert_eq!(resolve_app_runtime_workers(0, None), 1);
    }
}

/// Install the application runtime into Tauri's global slot.
///
/// Called as the LAST thing [`main`] does before `run_app`, and nothing before
/// it may touch a runtime: `tauri::async_runtime::set` PANICS when the slot is
/// already filled, and the slot is filled lazily by the first
/// `tauri::async_runtime::{spawn, block_on, handle}` anywhere in the process.
/// The call site says why it is last rather than first — the CLI doors above it
/// `process::exit`, and would otherwise pay for a runtime they discard.
///
/// Fail-open in both directions, the same posture
/// `mcp_api::serve::serve_on_dedicated_runtime` takes for the same reason — a
/// degraded runtime is strictly better than no runner:
/// - a runtime we cannot BUILD leaves Tauri to build its own (today's behaviour);
/// - a slot that is already TAKEN is caught rather than fatal, and the runtime
///   we built is dropped so it does not leave workers behind.
///
/// **What the already-taken branch looks like to an operator.**
/// `startup_panic::install_startup_panic_hook` is installed EARLIER in `main`,
/// and a global panic hook runs on every panic whether or not a `catch_unwind`
/// swallows it. So the caught `set` panic still writes a `runner-panic.log` and
/// still chains to the previous hook's backtrace. The runner then proceeds
/// normally, so that artifact is a diagnostic, not a crash — it is named here
/// because an operator finding it would otherwise reasonably read it as one.
/// (It is not mistakable for a user-facing crash warning: `crash_dumps` scans a
/// different directory for a different header format.)
fn install_app_runtime() {
    let workers = app_runtime_worker_threads();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .thread_name("app-rt")
        // Names this runtime's SCHEDULER workers for the runtime-lag probe's
        // attribution tally (tokio fires `on_thread_park` from workers only).
        .on_thread_park(qontinui_runner_lib::runtime_lag::note_worker_thread)
        .on_thread_stop(qontinui_runner_lib::runtime_lag::forget_worker_thread)
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!(
                "app runtime: could not build the pinned application runtime ({e}). Tauri will \
                 build its own with one worker per CPU; the thread lane will read high on a \
                 high-core box."
            );
            return;
        }
    };

    let handle = rt.handle().clone();
    let lag_handle = rt.handle().clone();
    let installed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        tauri::async_runtime::set(handle);
    }))
    .is_ok();

    if installed {
        // Plan 2026-10-19-runner-ui-wedge-signal-fires-when-the-app-runtime-
        // is-starved-by-process-spawns, Phase 0: measure whether `app-rt` is
        // being scheduled, from an OS thread it cannot starve. The attribution
        // rig is built now, at boot, so a starvation capture never has to
        // spawn its worker thread during the incident.
        qontinui_runner_lib::runtime_lag::install_attribution(crate::paths::get_dev_logs_dir());
        qontinui_runner_lib::runtime_lag::register_runtime(
            qontinui_runner_lib::runtime_lag::APP_RUNTIME_NAME,
            &lag_handle,
            workers,
        );
        // Builds with the `debug-hooks` feature only (temp/test runners):
        // `QONTINUI_DEBUG_BLOCK_APP_WORKERS_SECS=<n>` parks every `app-rt`
        // worker once, for the Phase 0 / Phase 3 arming checks. The
        // release-checked primary keeps debug_assertions on, so
        // debug_assertions is not a safe gate; elsewhere this is a no-op.
        qontinui_runner_lib::runtime_lag::debug_block_workers_from_env(&lag_handle, workers);
        // Held for the life of the process; `set` took only a Handle, so
        // DROPPING this runtime would shut down the one Tauri just published.
        // `install_app_runtime` runs exactly once, so the cell is empty here —
        // but a `let _ =` would turn a future second call into exactly that
        // silent shutdown, so the failure is made loud instead.
        if let Err(orphan) = APP_RUNTIME.set(rt) {
            // Unreachable: `install_app_runtime` has one call site and runs
            // once. Spelled out anyway because the obvious `let _ =` would
            // DROP `orphan` here — and `Runtime::drop` shuts the runtime down,
            // which is precisely the runtime `tauri::async_runtime::set` is
            // now holding a `Handle` to. Leaking it is the correct outcome for
            // a process-lived runtime, and keeps this function fail-open
            // rather than panicking on an impossible branch.
            eprintln!(
                "app runtime: the runtime cell was already filled; leaking the \
                 second runtime rather than shutting down the installed one."
            );
            std::mem::forget(orphan);
        }
    } else {
        eprintln!(
            "app runtime: Tauri's async runtime was already initialized before \
             install_app_runtime() ran — the pinned runtime was NOT installed. Dropping it."
        );
        drop(rt);
    }
}

/// The process allocator: `std::alloc::System`, observed. On a null return it
/// writes an `alloc_failure` line to `wedge-incidents.log` — at most 8 per
/// process, through a handle `crash_observability::install_live_crash_writer`
/// opens — and returns the null unchanged. A fallible caller (`try_reserve`)
/// then handles it and the process lives; anywhere else the default handler
/// aborts exactly as before — but the next
/// boot's harvest can now say the runner died of an allocation failure, with
/// the last memory reading, instead of `unknown (WER harvest)`. The success
/// path is one null check. Plan
/// `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated`
/// Phase 0; see `qontinui_runner_lib::alloc_breadcrumb` for the rules its
/// failure arm lives by. Registered HERE, in the runner bin only: the lib's
/// other binaries keep the plain system allocator.
#[global_allocator]
static GLOBAL_ALLOCATOR: qontinui_runner_lib::alloc_breadcrumb::RunnerAlloc =
    qontinui_runner_lib::alloc_breadcrumb::RunnerAlloc::runner();

/// `QONTINUI_TEST_PRE_BIND_DELAY_MS` — fault injection that delays the MCP API
/// listener's bind by the given milliseconds.
///
/// Exists so the wedge detector's never-answered arm (plan
/// `2026-11-04-runner-wedge-detector-reads-a-boot-as-a-wedge-and-never-bound-is-silent`,
/// Phase 2) can be driven on a temp runner: a boot that never binds is
/// otherwise unreproducible on demand. Compiled into builds with the
/// `debug-hooks` feature only, like the runner's other deliberate-breakage
/// hooks: the release-checked primary keeps `debug_assertions` on, so
/// `debug_assertions` is not a safe gate. Honoured only on a secondary instance
/// (`instance::is_secondary`) even there. Logged loudly when honoured, because
/// a runner that is slow to bind ON PURPOSE must never be mistaken for one that
/// is slow by accident.
#[cfg(feature = "debug-hooks")]
fn test_pre_bind_delay() -> Option<std::time::Duration> {
    let raw = std::env::var("QONTINUI_TEST_PRE_BIND_DELAY_MS").ok()?;
    if !instance::is_secondary() {
        warn!(
            "QONTINUI_TEST_PRE_BIND_DELAY_MS is set but this is the PRIMARY runner; ignored \
             (honoured only on a named/secondary instance)"
        );
        return None;
    }
    let ms: u64 = match raw.trim().parse() {
        Ok(ms) => ms,
        Err(_) => {
            warn!(
                "QONTINUI_TEST_PRE_BIND_DELAY_MS={raw:?} is not a number of milliseconds; ignored"
            );
            return None;
        }
    };
    warn!(
        delay_ms = ms,
        "QONTINUI_TEST_PRE_BIND_DELAY_MS is set (debug-hooks build): FAULT INJECTION — the MCP \
         API listener will not bind for another {ms} ms. The wedge detector is expected to \
         report never_bound if this exceeds its grace."
    );
    Some(std::time::Duration::from_millis(ms))
}

/// The inert twin: without the `debug-hooks` feature there is no switch.
#[cfg(not(feature = "debug-hooks"))]
fn test_pre_bind_delay() -> Option<std::time::Duration> {
    None
}

fn main() {
    // Cap glibc's malloc arenas FIRST, while this is surely the only thread:
    // once more than 8 arenas exist glibc fixes its limit, and a later
    // `mallopt` returns 1 and changes nothing. Logs nothing (logging does not
    // exist yet); `run_app` reports the attempt. A no-op off linux-gnu. Plan
    // `2026-11-11-runner-glibc-arena-retention-and-whole-log-tail` Phase 1;
    // `tests/repo_lints/arena_cap_is_mains_first_statement.rs` keeps it first.
    qontinui_runner_lib::malloc_tuning::apply_arena_cap_at_startup();

    // Anchor the process clock (`health_monitor::MONOTONIC_EPOCH`) as early as
    // possible: every boot-stage offset and the bind latency are measured from
    // it, and the never-answered grace starts from it. This stamp precedes
    // `init_logging`, so its log line goes nowhere; the stage is still
    // recorded (it is the `+0` the later stage lines are offsets from).
    boot_stage::stamp(boot_stage::BootStage::ProcessStart);

    // A SUBJECT runner (`QONTINUI_INSTANCE_ROOT` set) validates its launch env
    // and roots its locations BEFORE anything below reads a path; a no-op for
    // the primary. Right after the arena cap, while still single-threaded —
    // see the fn's doc.
    instance::enforce_instance_root_at_startup();

    // The capability manifest (`--capability-manifest[ --json]`,
    // `--capability-manifest-doc`). Same posture as the `env …` CLI below and
    // for the same reason: it must run BEFORE the single-instance plugin, or a
    // manifest request against a box with the runner already open would be
    // forwarded to the GUI and answer nothing. Ordered first because it is the
    // cheaper allow-list check and neither door can match the other's argv.
    if let Some(code) = try_headless_manifest() {
        std::process::exit(code as i32);
    }

    // The upgrade's headless doors (`--provenance`, `--upgrade-guard <record>`)
    // — same posture and the same reason as the manifest above: before the
    // single-instance plugin, so the guard and a candidate's identity read
    // never reach a running GUI. A bare launch, a deep link and
    // `--upgrade-successor` fall through.
    if let Some(code) = runner_upgrade::cli::try_headless_upgrade_door() {
        std::process::exit(code);
    }

    // Pre-GUI CLI mode (Phase 1a — devenv enrollment). `qontinui-runner env
    // <sub> …` runs the enrollment CLI (enroll / capture / show) and exits
    // BEFORE any Tauri/GUI init, so the installed runner binary doubles as the
    // on-box enroll tool with no separately-bundled sidecar. Runs before the
    // single-instance plugin registers, so a CLI invocation never gets forwarded
    // to a running GUI instance. Only allow-listed subcommands divert; a bare
    // launch / `qontinui://` deep-link falls through to the GUI below.
    if let Some(code) = qontinui_runner_lib::profile_cli::try_run_cli() {
        std::process::exit(code as i32);
    }

    // Enable backtraces in crash dumps for better diagnostics
    std::env::set_var("RUST_BACKTRACE", "1");

    // Every `claude` the runner spawns inherits DISABLE_AUTOUPDATER=1, so no
    // runner-hosted session swaps the shared binary under its live peers
    // (lifecycle plan Phase 82; `session::claude_hook` module docs). The USER's
    // own opt-out is read first: after the export this process's environment
    // would show the runner's value, and the runner-owned updater must honour
    // only the user's (`claude_cli_update::capture_user_opt_out`).
    claude_cli_update::capture_user_opt_out();
    session::claude_hook::export_auto_updater_off();

    // Export the machine profile's outbound-network settings (HTTPS_PROXY /
    // HTTP_PROXY from `network.proxy_url` when the operator set neither, and
    // NO_PROXY always including loopback) into this process's environment, so
    // every reqwest client, the three WebSocket transports (through
    // `outbound_net::connect_ws`), `git` and the spawned `claude` CLI agree
    // (plan `2026-10-10-spec-front-end-phase-9-generic-boundary`, C2). HERE,
    // beside the other `set_var`, because writing the environment is sound only
    // while no other thread exists — before the runtime below. The one thing
    // the step runs besides env writes is the Windows-only `git config` probe
    // (when the profile says `network.trust: "os"`); it runs FIRST and waits
    // (bounded) for its pipe-reader threads to finish, and every env write
    // happens after it. Nothing is logged here — logging does not exist yet;
    // the outcome, including a failed probe, is logged by
    // `outbound_net::log_startup_posture` in `run_app`.
    qontinui_runner_lib::outbound_net::apply_profile_environment_at_startup();

    // Take every listening socket handed to this process through the
    // `sd_listen_fds(3)` protocol (a systemd socket unit, or a predecessor's
    // handoff) and REMOVE `LISTEN_PID` / `LISTEN_FDS` / `LISTEN_FDNAMES`, so no
    // child believes the fds are its own; each taken fd is marked
    // close-on-exec. HERE, beside the other environment writes, because
    // removing a variable is sound only while no other thread exists. Nothing
    // is validated or served yet, and nothing is logged (logging does not
    // exist); `run_app` logs the outcome and starts answering an adopted API
    // listener. Plan
    // `2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback`,
    // Phase 2.
    qontinui_runner_lib::listeners::adopt_inherited_at_startup();

    // Install the startup-panic hook FIRST, before any other setup. Panics
    // during early init (database connection, Tauri builder, axum router
    // construction) would otherwise vanish — the process exits with code 1
    // and the supervisor sees only that. This hook writes a one-file-per-boot
    // `runner-panic.log` the supervisor reads after a non-zero exit.
    startup_panic::install_startup_panic_hook();

    // Initialize lifecycle debugging BEFORE anything else
    debug_lifecycle::init_lifecycle_debug();

    // Wire the coord `/ws` lanes' 401 recovery to the device-JWT refresher.
    // Installed HERE, before any lane can open a socket, because the hook is
    // first-installation-wins and an uninstalled one degrades silently to the
    // refresher's own ~5 min poll.
    //
    // The indirection is a crate-boundary fact, not a preference: the four
    // lanes connect through `qontinui_runner_lib::coord_ws` (lib, because
    // `env_agent` lives there) and the refresher is `mcp::device_jwt_refresher`
    // (bin), so lib cannot name it. `kick_device_jwt_refresher` is async and
    // no-ops when no refresher is running, hence the detached spawn.
    qontinui_runner_lib::coord_ws::set_unauthorized_hook(|| {
        tokio::spawn(async {
            mcp::device_jwt_refresher::commands::kick_device_jwt_refresher().await;
        });
    });

    // Per-monitor DPI awareness must be set before any screen capture
    // (Windows: PROCESS_PER_MONITOR_DPI_AWARE_V2). No-op on macOS/Linux.
    screen::ensure_dpi_awareness();

    // Install the PINNED, NAMED application runtime into Tauri's global slot
    // before anything can fill it lazily. Left to itself, `tauri::async_runtime`
    // builds `tokio::runtime::Runtime::new()` — one worker per CPU, every
    // thread called `tokio-rt-worker`, and the blocking pool named the same.
    // See [`install_app_runtime`] and plan
    // `2026-09-18-the-runner-thread-pressure-guard-is-a-latch-not-back-pressure`.
    //
    // Placed HERE rather than at the top of `main` deliberately. Everything
    // above either returns without touching a runtime or `process::exit`s
    // (`try_headless_manifest`, `profile_cli::try_run_cli`), so installing
    // earlier would build a 16-worker runtime for `--capability-manifest` and
    // `qontinui-runner env …` and then throw it away. This is the last point
    // before `run_app`, and `run_app` is where the first
    // `tauri::async_runtime::*` call in this process can occur.
    install_app_runtime();

    let result = std::panic::catch_unwind(run_app);

    match result {
        Ok(Ok(())) => {
            info!("Application exited successfully");
            debug_lifecycle::log_exit("Normal exit", 0);
        }
        Ok(Err(e)) => {
            error!("Application error: {}", e);
            debug_lifecycle::log_exit(&format!("Application error: {}", e), 1);
            std::process::exit(1);
        }
        Err(panic) => {
            error!("Application panicked: {:?}", panic);
            debug_lifecycle::log_exit(&format!("Panic in main: {:?}", panic), 2);
            std::process::exit(2);
        }
    }
}

fn run_app() -> Result<(), Box<dyn std::error::Error>> {
    // Read every QONTINUI_* / WEBVIEW2_* env var that influences startup
    // exactly once. All downstream code reads from this snapshot via the
    // Tauri-managed `Arc<RunnerLaunchEnv>` instead of re-parsing env vars.
    // See `launch_env.rs` for the full list and rationale.
    let launch_env: launch_env::SharedLaunchEnv = Arc::new(launch_env::RunnerLaunchEnv::read());

    // Read persisted OTel settings so the tracing pipeline uses saved config
    let otel_config = crate::settings::get_otel_settings();
    // Load-bearing binding, not a leftover. It holds THREE `Drop` guards (OTel,
    // the non-blocking file writer, the non-blocking console writer) and each
    // one silences its sink the moment it drops. The leading underscore in the
    // NAME keeps the binding alive for the whole scope; a bare `_` would drop
    // it immediately and take all three sinks down with it.
    let _logging_result = init_logging(LoggingConfig {
        otel: otel_config,
        ..LoggingConfig::default()
    })?;
    setup_panic_handler();

    // The proxy rung `main` resolved before logging existed (and an explicit
    // UNKNOWN when a PAC script is configured, which is not evaluated).
    qontinui_runner_lib::outbound_net::log_startup_posture();
    // The glibc arena cap `main` attempted before logging existed: requested
    // N, source, mallopt's return code. An attempt, not proof; the health
    // monitor's `allocator` line carries the arena count that shows it holds.
    qontinui_runner_lib::malloc_tuning::log_startup_attempt();

    // A self-managed upgrade's successor (`--upgrade-successor <record>`)
    // waits for its predecessor to exit BEFORE it adopts the inherited API
    // listener (two processes accepting on one socket would split clients
    // between a booting successor and a runner that may yet abort the
    // upgrade) and BEFORE the single-instance plugin registers: while the
    // predecessor lives, the plugin would forward this launch to it and exit
    // (plan
    // 2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback, D1).
    match runner_upgrade::cli::wait_for_predecessor_if_successor() {
        Ok(true) => {
            health_monitor::restart_never_answered_grace();
            info!("runner upgrade: the predecessor has exited; this successor continues its boot")
        }
        Ok(false) => {}
        Err(e) => {
            error!("runner upgrade: not starting as the successor: {e}");
            std::process::exit(1);
        }
    }

    // What `main` took from LISTEN_FDS before logging existed, then — when an
    // `api` listener was inherited — start answering it NOW, on the dedicated
    // API runtime, with 503 RUNNER_BOOTING until `mcp_api::start_server`
    // installs the router. Under a socket unit every connect made while this
    // process boots is already queued on that socket; accepting it this early
    // turns a silent wait into an answer. A plain launch inherits nothing and
    // this is a no-op, so the normal boot path is unchanged.
    qontinui_runner_lib::listeners::log_startup_adoption();
    mcp_api::start_early_api_if_inherited();

    // Best-effort live crash writer for the CATCHABLE subset (Windows
    // deliverable structured exceptions). The panic hooks above already write
    // a `crash_*.txt` for unwinding panics on every platform; this adds a
    // `SetUnhandledExceptionFilter` for SEH-deliverable faults. NEITHER hook
    // catches the `0xc0000409` / BEX64 `__fastfail` abort family — that is
    // covered by the boot-harvest below (`crash_observability::
    // harvest_boot_crash_evidence`, wired into Tauri `.setup`).
    crash_observability::install_live_crash_writer();

    // A SIGTERM / SIGHUP is a shutdown request: from here on it runs the
    // graceful quit (clean marker + `request_force_close` in handoff mode,
    // which leaves holder panes running exactly as a signal death did) instead
    // of reading as a crash. Installed this EARLY, synchronously, so no
    // boot-time await (the fleet publish's coord backoff ladder) can leave a
    // service stop on the default disposition. It is safe before setup: until
    // this boot has classified the previous marker, the watcher ends the
    // process at once WITHOUT stamping (so a prior crash is still read as
    // one); after the classification but before the app handle exists, it
    // stamps clean (a requested stop is a planned stop) and then ends at once.
    // A raw signal handler, NOT a runtime listener: see the module.
    shutdown_signals::install();

    // Start health monitoring to detect resource exhaustion
    health_monitor::start_health_monitor();
    boot_stage::stamp(boot_stage::BootStage::HealthMonitorStarted);

    // Kernel objects, kernel pool and OS process-creation latency (plan
    // `2026-10-19-fleet-is-blind-to-kernel-object-leaks-and-os-process-creation-latency`
    // D1): ONE `os-health` std::thread, started here on EVERY instance —
    // primary, secondary/temp, with or without a coord credential. It is
    // deliberately NOT behind `fleet::machine_state_publish_allowed` or the
    // secondary-instance gate (those govern PUBLISHING, which the primary's
    // resource sampler still alone does), and it never runs on a tokio
    // runtime: it must keep measuring while every runtime here is starved.
    os_health::start();

    // Initialize Windows Job Object so spawned AI processes are auto-killed
    // if the runner crashes (safety net for the explicit tree kill in shutdown).
    #[cfg(windows)]
    qontinui_runner_win32::init_job_object();

    info!("Starting Qontinui Runner v{}", env!("CARGO_PKG_VERSION"));

    // Report inherited Claude Code process-topology markers
    // (plan `2026-07-28-runner-transcript-persistence-env-leak` §5). The leak
    // ran unnoticed for months because nothing watched for it; this line alone
    // would have caught it. Spawn sites strip the markers, so panes are
    // unaffected — this reports what THIS process inherited, which is the
    // evidence of where the marker entered.
    {
        let inherited = qontinui_runner_lib::claude_env::inherited_session_markers();
        if !inherited.is_empty() {
            warn!(
                markers = %inherited.join(","),
                "{}",
                qontinui_runner_lib::claude_env::inherited_markers_detail(&inherited)
            );
        }
    }

    // Initialize Sentry for crash reporting (release builds only).
    // The guard must live for the entire application lifetime — when it drops, Sentry shuts down.
    //
    // Gated on the tenant's `egress_telemetry` switch (plan
    // 2026-10-10-spec-front-end-phase-9-generic-boundary, Phase 7), read at
    // boot: a flip applies at the next start, and the persisted answer makes a
    // tenant `off` hold before the first poll from the second start onwards.
    #[cfg(not(debug_assertions))]
    let _sentry_guard = std::env::var("SENTRY_DSN")
        .ok()
        .filter(|_| egress::telemetry_permitted_at_boot())
        .map(|dsn| {
            let guard = sentry::init((
                dsn,
                sentry::ClientOptions {
                    release: sentry::release_name!(),
                    environment: Some("beta".into()),
                    before_send: Some(std::sync::Arc::new(|event| {
                        info!("Sending error to Sentry: {:?}", event);
                        Some(event)
                    })),
                    ..Default::default()
                },
            ));
            info!("Sentry crash reporting initialized");
            guard
        });

    // Initialize DisplayProcessor with ActionLogProfile
    let mut display_processor = DisplayProcessor::new();
    display_processor.register_profile(ActionLogProfile::with_default_config());
    let display_processor = Arc::new(TokioMutex::new(display_processor));

    // Initialize LocalStorage
    let local_storage = Arc::new(Mutex::new(
        LocalStorage::with_default_config().expect("Failed to initialize local storage"),
    ));

    // Initialize VideoRecordingService
    let video_recorder = Arc::new(Mutex::new(VideoRecordingService::new()));

    // Initialize PostgreSQL.
    //
    // TWO arms, selected by CONFIGURATION -- see `select_db_arm` for the full
    // contract. A profile `database_url` (or `RUNNER_DATABASE_URL`) takes the
    // external arm; its absence boots the bundled cluster.
    //
    // What is deliberately NOT restored is the old IMPLICIT selection: try
    // `:5432`, and treat a failed connect as "use embedded". That made the
    // answering database depend on whether an unrelated project's container
    // happened to be listening, which is the defect P4 correctly named. The
    // choice is now explicit, and `QONTINUI_FORCE_EMBEDDED_PG` /
    // `QONTINUI_DISABLE_EMBEDDED_PG` keep each arm reachable on a box
    // configured for the other -- without them the bundled cluster is
    // untestable exactly where it is developed.
    //
    // Topology guidance (coord decision record `dev-database-topology`): a
    // fleet/server-side dev box SETS `database_url` and points at the canonical
    // stack, whose PostgreSQL is a patch release away from production's; the
    // bundled cluster is two majors above it and carries no pgvector, so it is
    // the end-user shape rather than the parity shape.
    //
    // Uses a dedicated tokio runtime for the one-shot async connection —
    // cannot use tauri::async_runtime::block_on here because the Tauri
    // runtime hasn't started yet. PG pool connections are tied to their
    // creating runtime, so this same runtime stays alive for the rest of
    // the bootstrap path.
    let pg_db: Arc<crate::database::pg::PgDb> = {
        let profile = qontinui_runner_lib::profiles::load();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .thread_name("pg-boot-rt")
            .build()
            .expect("Failed to create tokio runtime for PG initialization");

        boot_stage::stamp(boot_stage::BootStage::DatabaseArmSelect);
        let pg = select_db_arm(&rt, &profile);
        boot_stage::stamp(boot_stage::BootStage::DevAppsAndOnlineLearning);

        // Gated on `pg_available_since_boot()` rather than on the arm: before
        // P4 `bootstrap_dev_apps` sat INSIDE the external arm's success branch,
        // so an embedded-arm runner silently never ran it. Keep it here. (Not
        // `pg_available()`: that is the PG breaker's live state, and one
        // runtime blip at this moment must not skip one-shot boot work.)
        if crate::database::pg::pg_available_since_boot() {
            // spec-multi-app Stream F.1: register dev apps (runner, web,
            // supervisor) on startup so the multi-tenant Spec API has entries
            // to serve. Gated on `QONTINUI_DEV_BOOTSTRAP=1` so production
            // runners do not register the developer's hard-coded sibling-repo
            // layout. Idempotent — failures are swallowed.
            if let Err(e) = rt.block_on(crate::database::pg::apps::bootstrap_dev_apps(&pg)) {
                warn!(
                    "PG bootstrap: bootstrap_dev_apps failed (non-fatal): {:?}",
                    e
                );
            }
        }

        pg
    };

    // SQLite span layer, queue recovery, JSON migration, seed rules, and
    // check-group repair removed — all persistence now via PgDb.

    // Initialize online learning singletons (model router bandit + drift monitor)
    {
        let ol_pg = pg_db.clone();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .thread_name("online-learn-rt")
            .build()
            .expect("Failed to create tokio runtime for online learning init");
        rt.block_on(online_learning::initialize(&ol_pg));
    }

    // Row 2 Phase 1: publish this runner's DeviceBudget to coord.devices
    // (the box's hardware and CI reservation; coord derives the agent count).
    // Best-effort — failures log a warning and the runner still boots.
    // Phase 3 (Unified Devices Registry): now POSTs to coord HTTP rather
    // than direct-PG UPSERT, with exponential-backoff retry preserving the
    // runner-bootable-when-coord-down property. See
    // `plans/2026-05-14-fleet-topology-and-build-pool-design.md` §3.2
    // and `fleet.rs::publish_on_startup`.
    //
    // STARTUP-RESILIENCE (§8): this call is `await`-ed NOT here on the
    // critical boot path, but inside the dedicated "fleet-publishers" thread
    // below (after the heartbeat block). `publish_on_startup` is already
    // fail-open at the value level, but on a coord 503 its exponential-backoff
    // retry ([2,4,8,16,32,60]s + 10s timeouts) blocks ~60-120s. Running it
    // synchronously here delayed `run_app()` from reaching the MCP `/health`
    // bind (downstream in `.setup()` → `mcp_api::start_server`), so the
    // supervisor health-probe killed the runner before it could come up
    // (the 2026-06 startup outage). Detaching it onto the publishers runtime
    // keeps coord-base latency entirely OFF the `/health`-bind critical path.
    //
    // The clone below is taken here so the borrow is resolved before `pg_db` is
    // moved into later state. It is no longer for the budget publish — that
    // parameter was vestigial from the direct-PG era and unread since Phase 3
    // moved the write to coord HTTP, so it is gone. The pool is still needed on
    // that thread by `env_agent::publish_pg_pool`, which hands it to the
    // lib-side `db_schema` collector.
    let publishers_thread_pg = pg_db.clone();

    // Record, once, the workspace root this machine already resolves to. Never
    // overwrites a configured value and never invents a path. See
    // `workspace_paths` and
    // plans/2026-08-04-remove-hardcoded-machine-paths-from-product-code.md.
    //
    // MUST stay ABOVE the publisher/census/reclaim/agent-runtime threads spawned
    // below, all of which resolve the workspace root. Phase 0 could afford to run
    // after them because the hardcoded `D:/qontinui-root` fallback still answered
    // for every consumer; Phase 2 deleted that fallback, so a consumer resolving
    // before this has written would get one boot's worth of unresolved root on an
    // installed binary. This ordering is the precondition Phase 0's own module
    // doc named for exactly this phase.
    //
    // It is a settings read plus at most one small write — no network, no
    // subprocess — so it does not reintroduce the boot-path latency the comment
    // above fights to keep off the `/health` bind.
    if let Err(e) = workspace_paths::persist_resolved_workspace_root() {
        warn!("workspace root migration failed (non-fatal): {}", e);
    }
    // Same shape, same ordering argument: the plan adapter's loop below reads
    // `paths.plans_dir` (every tick, but its FIRST tick is what decides whether
    // this boot scans at all), so any env-seeded value (the retired shim, or an
    // operator-exported `QONTINUI_PLANS_DIR` outside runner context) must be in
    // the setting before that thread spawns.
    if let Err(e) = plans_dir_migration::persist_env_plans_dir() {
        warn!("plans dir migration failed (non-fatal): {}", e);
    }

    // The login-shell PATH read every hosted-session child's base PATH folds
    // in (plan 2026-11-12-runner-hosted-linux-session-has-no-cargo-on-path).
    // It runs on its own thread with a hard timeout, so neither this boot nor
    // any spawn waits for it; until it answers children get the cargo-home
    // fallback dirs.
    terminal::child_path::start_login_shell_read();

    // fleet heartbeat — see plan §5 and fleet.rs::spawn_heartbeat.
    //
    // Periodic HTTP POST `{device_id, hostname}` to coord's
    // `/coord/devices/register` (Phase 3 Unified Devices Registry; was
    // `/coord/machine/register`), refreshing `coord.devices.last_seen_at`
    // so coord's push-aware liveness ladder (plan 2026-05-18-push-aware-
    // fleet-liveness §4) recognizes this runner as alive even when the
    // inbound probe can't reach us (NAT/firewall asymmetry).
    //
    // We need a long-lived runtime here, but there is no ambient tokio
    // runtime at this point in `run_app` (Tauri's runtime is constructed
    // later in `tauri::Builder::run`). So park a dedicated OS thread
    // hosting a multi-thread runtime, kept alive forever via a `pending`
    // future. Same posture as the supervisor's interval-style background
    // tasks — a one-shot `block_on` is the wrong shape because the
    // heartbeat task lives for the runner's entire lifetime.
    // The heartbeat gets its OWN OS thread + single-thread runtime,
    // isolated from the publisher/census/reclaim/agent-runtime tasks
    // below. Those siblings walk dozens of git worktrees with
    // synchronous `git` subprocess calls and real-file stat sweeps,
    // which block their runtime's only worker for minutes at a time on
    // a busy machine. When all five tasks shared one worker thread, the
    // heartbeat starved into silent multi-minute stalls — the
    // 2026-06-03 fleet-liveness outage: the device aged out of
    // `/coord/fleet/state` (120s TTL vs 30s cadence) while the loop
    // neither ticked nor warned, on a freshly-built binary. A
    // current_thread runtime hosting ONLY the 30s heartbeat guarantees
    // fleet liveness can't be starved by sibling blocking work.
    std::thread::Builder::new()
        .name("fleet-heartbeat".to_string())
        .spawn(|| {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .thread_name("fleet-hb-rt")
                .on_thread_park(qontinui_runner_lib::runtime_lag::note_worker_thread)
                .on_thread_stop(qontinui_runner_lib::runtime_lag::forget_worker_thread)
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    warn!(
                        "fleet::heartbeat: failed to build dedicated tokio runtime ({e}). \
                         Skipping periodic heartbeat — runner still boots."
                    );
                    return;
                }
            };
            rt.block_on(async {
                qontinui_runner_lib::runtime_lag::register_runtime(
                    "fleet-hb-rt",
                    &tokio::runtime::Handle::current(),
                    1,
                );
                // Plan `2026-09-13-drained-runner-never-reaches-idle` D2: read
                // this device's coord drain once at boot, before any restore or
                // resume decides against the not-yet-read (Unknown) state. The
                // boot resume awaits it; the heartbeat below keeps it fresh.
                tokio::spawn(coord_drain_state::boot_read());
                fleet::spawn_heartbeat();
                // Budget re-assert rides THIS thread, not `fleet-publishers`,
                // for the same reason the heartbeat does: the publisher
                // runtime's sweeps block their only worker for minutes at a
                // time. It is also the thread that demonstrably survived the
                // 2026-07-28 incident window. See
                // `fleet::spawn_budget_republisher` for why a one-shot boot
                // publish left a clobbered capacity column stuck for six days.
                fleet::spawn_budget_republisher(fleet::MachineRole::Agent);
                // Pressure-stop delivery rides this thread too, but UNGATED:
                // every instance's guard refuses its own spawns and queues
                // its own stops, so every instance flushes its own queue
                // (plan 2026-12-09-pressure-stops-from-secondary-runners-
                // never-reach-coord). The republisher above stays primary-only.
                pressure_stop::spawn_flusher();
                // The `runner_database` report rides this thread too: it must
                // keep reporting when the box is in trouble, which is exactly
                // when the publishers runtime is blocked.
                fleet::database_report::spawn_database_report_publisher();
                // Park this thread's runtime forever so the spawned
                // interval task keeps ticking for the runner's lifetime.
                std::future::pending::<()>().await;
            });
        })
        .map(|_| ())
        .unwrap_or_else(|e| {
            warn!(
                "fleet::heartbeat: failed to spawn dedicated OS thread ({e}). \
                 Skipping periodic heartbeat — runner still boots."
            );
        });

    std::thread::Builder::new()
        .name("fleet-publishers".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .thread_name("fleet-pub-rt")
                .on_thread_park(qontinui_runner_lib::runtime_lag::note_worker_thread)
                .on_thread_stop(qontinui_runner_lib::runtime_lag::forget_worker_thread)
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    warn!(
                        "fleet::publishers: failed to build dedicated tokio runtime ({e}). \
                         Skipping tree publisher / census / reclaim / agent runtime — \
                         runner still boots."
                    );
                    return;
                }
            };
            rt.block_on(async {
                qontinui_runner_lib::runtime_lag::register_runtime(
                    "fleet-pub-rt",
                    &tokio::runtime::Handle::current(),
                    1,
                );
                // STARTUP-RESILIENCE (§8): the one-shot DeviceBudget publish,
                // moved OFF the boot critical path (see the `publishers_thread_pg`
                // comment up by the PG bootstrap). It's `await`-ed here on the
                // publishers runtime so a coord 503 (its ~60-120s backoff
                // ladder) can no longer delay `run_app()` reaching the MCP
                // `/health` bind. Nothing downstream depends on its
                // completion — it's a best-effort registry UPSERT, and
                // `fleet::spawn_budget_republisher` (on the heartbeat thread)
                // re-asserts the budget columns thereafter, so a boot-time
                // failure self-heals within one re-publish interval rather
                // than persisting for the process's lifetime.
                // It runs FIRST in this block so the initial registration
                // still happens promptly once coord is reachable, before the
                // periodic publishers begin their cadences.
                // No-op on a secondary instance — see
                // `fleet::machine_state_publish_allowed`.
                fleet::publish_on_startup(fleet::MachineRole::Agent).await;

                // Fleet auto-response rules: arm from the on-disk cache first
                // (so a session that hit the transient rate-limit message during
                // a restart is recovered before the first network fetch), then
                // start the periodic fetch loop that refreshes the rule set from
                // the qontinui-web backend. Best-effort: a coord/web outage
                // leaves the cached rules in place. See
                // `terminal::auto_response_fleet`.
                terminal::auto_response_fleet::reload_from_cache_at_boot();
                terminal::auto_response_fleet::spawn_fetch_loop();

                // Fleet auto-response matcher: a debounced poll of every live
                // terminal's RENDERED VT grid. Scanning the rendered screen
                // (not the raw byte stream) is what lets the engine see the
                // rate-limit error inside a full-screen TUI like Claude Code,
                // which paints each whole frame as one synchronized-output
                // update; on a fresh on-screen match it submits the rule's
                // prompt into that session after a per-rule backoff. See
                // `terminal::auto_response`.
                terminal::auto_response::spawn_grid_scan_loop();

                // Usage-limit watcher: the same grid-scan approach for the
                // Claude CLI's token-exhaustion messages. A debounced poll of
                // every live terminal's rendered screen hands a (probe-guarded)
                // hint to `account_migration` when a session's account is
                // exhausted. Scanning the grid (not the raw byte stream) is what
                // lets it see the limit message inside a full-screen TUI. See
                // `terminal::usage_limit`.
                terminal::usage_limit::spawn_grid_scan_loop();

                // Visibility sweeper (Phase 5 of
                // `plans/2026-07-28-runner-many-sessions-performance.md`).
                // Settles the two deferred jobs the visibility tiers own —
                // flushing a held window (`background`, and `unwatched` too
                // when that tier is given a cadence) and emitting the ≤1 Hz
                // `terminal-activity` digest for the `unwatched` sessions that
                // still owe one — when a session goes QUIET, which is exactly
                // when the reader thread is parked in a blocking PTY read and
                // can only act on the next byte. Also prunes visibility reports from closed
                // pop-out windows. See `terminal::visibility`.
                terminal::visibility::spawn_sweeper();

                // Plan 2026-05-19-coordinator-production-readiness.md
                // Phase 1 — periodic primary-tree state publisher. These
                // four tasks share one worker thread; they're all
                // best-effort publishers/pollers that tolerate delaying
                // each other (unlike the heartbeat above, which feeds
                // coord's 120s liveness TTL and must never be starved).
                fleet::spawn_tree_publisher();
                // Fleet-wide auto-fresh engine (P3 — fleet-fresh test-target routing).
                // Periodically polls coord for auto_fresh designations and pulls+builds
                // registered apps to keep deployed versions at upstream HEAD.
                fleet::spawn_auto_fresh_engine();
                // Machine-side dev-environment capture agent
                // (feat/devenv-environments). Publishes the live PG pool so the
                // lib-side `db_schema` collector can reach it, then spawns the
                // periodic capture task. Both are best-effort: the task no-ops
                // until the machine is enrolled (`qontinui_profile env enroll`),
                // gates enrollment INSIDE its loop (so a mid-session enroll is
                // picked up), and logs+swallows push failures. NEVER awaited
                // synchronously — kept off the boot critical path like the
                // sibling publishers above.
                qontinui_runner_lib::env_agent::publish_pg_pool(
                    publishers_thread_pg.pool().clone(),
                );
                // Same lib↔bin bridge, for the workspace root. The `versions`
                // collector reads the repo checkouts, and `workspace_paths` —
                // the crate's ONE door to that question — lives in THIS crate,
                // unreachable from the lib. Publishing the door keeps the
                // collector off a second resolver (plan
                // `2026-08-04-remove-hardcoded-machine-paths-from-product-code`,
                // slice 5 Phase 8).
                //
                // The FUNCTION is published, not the value it returns today, and
                // unconditionally. `workspace_paths` reads the operator-editable
                // `paths.workspace_root` setting on every call, so a correction
                // made while the runner is up reaches the next capture instead of
                // waiting for a restart fleet policy forbids. Publishing a value
                // guarded by `if let Some(..)` also meant a boot on which nothing
                // resolved published nothing, permanently — the keys could never
                // appear afterwards, however the operator fixed the setting.
                qontinui_runner_lib::env_agent::collectors::publish_workspace_root(
                    crate::workspace_paths::runner_workspace_root,
                );
                // Same bridge again for `paths.plans_dir`, which the `harness`
                // collector renders root-relative. The setting lives behind
                // this crate's settings facade; the door re-reads it per call
                // and runs it through the adapter's own resolver so the
                // capture and the scan agree on what "unset" means.
                qontinui_runner_lib::env_agent::collectors::publish_plans_dir(
                    runner_plans_dir_setting,
                );
                // And for the effective account-selection mode + its source
                // (`fleet` | `local` | `pinned`): the resolver and the
                // fleet-policy cache it reads live in this crate, so the
                // `claude_accounts` section reports what actually governs
                // through this door rather than a re-derived second rule.
                qontinui_runner_lib::env_agent::collectors::publish_account_selection(
                    runner_effective_account_selection,
                );
                qontinui_runner_lib::env_agent::spawn_env_capture();
                // Phase 3 — dispatched self-enroll: subscribe to coord's
                // `events.devenv.enroll_requested.<device_id>` directive on its
                // own WS connection (isolated from the agent-spawn subscriber) and
                // enroll THIS machine via the shared env_agent::enroll core.
                qontinui_runner_lib::env_agent::directive::spawn_enroll_directive_subscriber();
                // Session Bus Phase 3b directed-message delivery executor is
                // RETIRED in favor of `mcp::session_message_poller` (in-session
                // continuation delivery, plan 2026-06-21 Phase 2), which adds
                // the PTY idle gate (never clobber a mid-turn session), dedup +
                // per-session cooldown, and reuses the in-process injection
                // primitive. The new poller is spawned device-scoped in
                // `mcp_api::start_server`. We do NOT spawn the old executor here
                // — two consumers of the same mailbox would double-inject.
                let _ = session_bus::spawn_session_bus_executor; // keep module live

                // Hook-free, runner-side WIP-attribution capture (sibling of
                // the tree publisher above). Reads each hosted session's Claude
                // transcript forward-only and POSTs file-edit attribution to
                // coord's /coord/wip-attribution. Gated OFF by default
                // (COORD_SESSION_ATTRIBUTION_ENABLED), so it's a no-op until
                // armed — but NOT for want of a consumer: coord's `orphaned_wip`
                // watcher branch and the `wip-owners` join both read the table
                // this would fill, and the former's INNER JOIN means it cannot
                // fire at all while we stay dark. What gates arming is the
                // cost/privacy of transcript parsing at fleet scale. Full
                // reasoning in the `session_attribution` module header.
                session_attribution::spawn_session_attribution();
                // Ξ_Worktree census (Phase 1) — periodic disk-footprint
                // + junction-status + volume-free-space census of every
                // on-disk git worktree, POSTed to
                // `/agents/<device_id>/worktree-census`. coord can't see
                // the operator's Windows disk; the runner is the only
                // vantage point. Default 300s cadence (env override
                // QONTINUI_WORKTREE_CENSUS_INTERVAL_SECS) — an order of
                // magnitude slower than the heartbeat/tree-publisher
                // because each tick stats real files under
                // node_modules/target (junctions are skipped, so a
                // junctioned 165GB target costs ~0).
                agent_worktree::census::spawn_census();
                // Ξ_Worktree reclaim (Phase 4) — periodically pull
                // coord's pending per-device reclaim instructions and
                // execute the INV-W4 safe path (unlink junctions FIRST,
                // then remove the worktree). remove_armed defaults OFF (the
                // poller only LOGS what it would do); coord arms it via
                // COORD_WORKTREE_RECLAIM_ENABLED. There is no rejunction
                // executor — coord no longer serves one.
                // Default 300s cadence (env
                // QONTINUI_WORKTREE_RECLAIM_INTERVAL_SECS). Same machine-
                // wide, anonymous, device-keyed posture as the census.
                agent_worktree::reclaim::spawn_reclaim();
                // Phase 4 (2026-07-15-vscode-coord-git-credential-prompt) —
                // one-shot best-effort sweep of stale credential-helper
                // config files (%TEMP%/qontinui-git-cred-*.json older than
                // 24h). Sessions normally remove their own file via the
                // SessionRegistry::close_by_id funnel; the sweep reaps files
                // orphaned by crashes/kills. Never fails or slows the boot.
                credential_helper::spawn_startup_sweep();
                // Scheduled-maintenance executor (Phase 1, plan
                // 2026-06-08-coord-scheduled-maintenance-subsystem) — a
                // sibling of the reclaim pull-loop. Periodically pulls
                // coord's pending per-device maintenance instructions
                // (GET /coord/maintenance/instructions/:device_id) and
                // executes the `checkout_main_ff_pull` branch-reset action,
                // re-checking the safety floor (clean + same branch +
                // ancestor-of-origin-default) on the live disk first.
                // Per-instruction `armed` defaults OFF → log-only dry-run
                // ("[maintenance dry-run] would reset …"); coord arms it
                // under COORD_MAINTENANCE_ENABLED. A real reset reports via
                // the git_ops record path; ack is the next census. Default
                // 300s cadence (env QONTINUI_MAINTENANCE_INTERVAL_SECS).
                // Same machine-wide, anonymous, device-keyed identity as
                // the reclaim poller (census::{load_device_id,coord_http_base}).
                agent_worktree::maintenance_executor::spawn_maintenance();
                // Ξ_Orphan cargo-target reaper — machine-wide local disk
                // hygiene for the reclaim blind spot. The worktree census/
                // reclaim only ever measures/removes the canonical
                // `<worktree>/target` (`src-tauri/target`) + `node_modules`
                // INSIDE enumerated worktrees; but agents deliberately build
                // into OUT-OF-TREE target roots (`target-wt-<slug>`,
                // `_cargo-targets/<slug>`, `cargo-target-coord`, …) via
                // cargo-guard's target-agent routing and CARGO_TARGET_DIR to
                // dodge build-lock contention. Those match no worktree pattern,
                // so the reaper never sees them — they filled D: to 1.3% free
                // (2026-07-23, ~1.35 TB recovered by hand). This poller reaps
                // that population: out-of-tree cargo target roots (a
                // `CACHEDIR.TAG` or `.rustc_info.json` marker —
                // `cargo_target_marker::has_cargo_marker`) that are not building (no held .cargo-lock, deepest artifact
                // mtime past the grace) and not reparse points, junction-safe.
                // DRY-RUN by default (logs "would reap"); armed via
                // COORD_ORPHAN_TARGET_REAP_ENABLED. Default 900s cadence
                // (QONTINUI_ORPHAN_TARGET_INTERVAL_SECS). No coord round-trip.
                // Instance-gated like spawn_disk_surveyor below: since Phase 2
                // this cycle runs the SAME machine-wide depth-bounded walk the
                // reclaim preview publishes, four times as often — ungated,
                // every secondary and every supervisor-spawned temp runner ran
                // its own full-machine sizing walk every 15 minutes, and once
                // the arming flag is flipped they would race each other over
                // the same paths.
                agent_worktree::orphan_target_reaper::spawn_orphan_reaper();
                // Ξ_Disk monitoring (plan 2026-08-07-product-disk-monitoring-
                // and-cleanup, Phase 1) — the free-space sample, DECOUPLED
                // from the census walk. Volumes used to ride only the final
                // chunk of that walk, which takes HOURS on this population
                // (one measured at 12.25h), so "how much disk is left" was
                // sampled a couple of times a day. This publisher samples
                // EVERY mounted volume — not just the ones hosting worktrees
                // — every 60s (env QONTINUI_VOLUME_SAMPLE_INTERVAL_SECS,
                // floored 60s), publishes it process-locally for the runner's
                // own surfaces, and POSTs a volumes-only body to the same
                // /coord/worktree-census/{device_id} endpoint (zero schema
                // change). Read-only and unarmable: it deletes nothing and
                // must answer mid-build, mid-emergency and coord-unreachable
                // (INV-D1). It belongs on THIS disk-hygiene runtime beside the
                // reaper, never on the heartbeat thread, which feeds coord's
                // 120s liveness TTL and must never be starved.
                agent_worktree::census::spawn_volume_publisher();
                // Ξ_Disk monitoring Phase 2 — the RECLAIM PREVIEW's snapshot
                // builder, serving `GET /disk/reclaimable`. Walks every cargo
                // target root on the machine (all four classes: in-repo
                // canonical, linked sibling worktrees, containers, bare
                // out-of-tree), classifies each with the SAME classifier the
                // reaper's destructive cycle uses, and sizes it — so the
                // preview cannot drift from what the verb would do. Sizing
                // terabytes is a multi-minute walk, so it publishes a snapshot
                // the route serves rather than rebuilding per request; the
                // first tick fires immediately. Read-only: it deletes NOTHING
                // and consults no arming flag, no coord, and no global
                // build-in-flight condition — a build in flight blocks one
                // item, never the report (INV-D1). Default 3600s cadence
                // (QONTINUI_DISK_SURVEY_INTERVAL_SECS, floored 300s).
                // Instance-gated like spawn_census: the walk is MACHINE-wide, so
                // the periodic tick runs only on the shared-root-owning
                // instance — otherwise every secondary and every
                // supervisor-spawned temp runner would start its own hourly
                // full-machine sizing walk over identical data, on the very
                // disk-pressured box this feature exists for. On-demand
                // (`?refresh=1`) still works everywhere.
                agent_worktree::disk_survey::spawn_disk_surveyor();
                // Ξ_FS backstop (Phase 5) — a defense-in-depth DETECTOR for
                // edits that leaked OUTSIDE any session worktree. Periodically
                // scans the SHARED canonical checkouts; alarms (POST
                // /coord/fs/observations with source=canonical_drift) on a
                // checkout that is dirty AND not covered by any live
                // kind=worktree claim. Tier-1 surface/attribute only — never
                // mutates the working tree. Gated OFF by default
                // (QONTINUI_FS_BACKSTOP_ENABLED); best-effort, never blocking.
                // Default 300s cadence (QONTINUI_FS_BACKSTOP_INTERVAL_SECS).
                agent_worktree::fs_backstop::spawn_backstop();
                // Subagent-stall-watchdog PR 5 — the typed evidence-probe
                // executor. A device-JWT pull-loop that answers coord's rung-2
                // supervisor probes with READ-ONLY, worktree-scoped evidence
                // (process liveness / newest mtime / git branch state /
                // artifact presence) so a lost-wakeup stall is distinguishable
                // from live-but-slow work. Same anonymous device-keyed identity
                // as the reclaim/maintenance pollers. Gated OFF by default
                // (RUNNER_PROBES_ENABLED); no-op + never spawns while dark.
                crate::mcp::probe_executor::spawn_probe_executor();
                // Phase 4 — coord-driven Claude Code subprocess runtime.
                // Subscribes to `events.agent.spawn_requested.<device_id>`
                // on coord WS and supervises the resulting `claude` CLI
                // child processes. No-op when no profile is configured.
                agent_runtime::spawn_runtime();
                // Runner-as-CI-node executor (plan 2026-07-15-runner-as-ci-
                // node-migration, Phase 2). Subscribes (on its own WS
                // connection, isolated from the agent-spawn subscriber) to
                // `events.ci.build_requested/<build_cancelled>.<device_id>`
                // and runs the repo's own `.qontinui/ci.toml` at the
                // dispatched SHA. Inert unless the `ci_node` setting is
                // enabled — while disabled it holds no socket and admits
                // nothing.
                ci_node::spawn_ci_node_runtime();
                // Harness markdown→work-unit adapter (plan
                // 2026-06-18-harness-markdown-to-workunit-adapter, P2 of the
                // plan-decoupling program) — periodic reconcile scan of the
                // operator's plans/ dir, pushing each plan's parsed work-unit
                // to coord's /coord/work-units API (edge-triggered, idempotent,
                // loud conflict surfacing). Spawned iff a coord base is
                // configured; whether it SCANS is decided every tick from the
                // `paths.plans_dir` setting (no env override — the setting is
                // the only source), so a runner with the markdown-plan tier
                // off idles in the loop and picks the directory up within one
                // interval of the operator setting it, no restart. The setting
                // is read through a closure supplied here because the settings
                // store lives in this binary, not the lib crate. See
                // `plan_workunit_adapter::trigger`.
                {
                    let paths: qontinui_runner_lib::plan_workunit_adapter::PathReader =
                        std::sync::Arc::new(|| {
                            let p = config_facade::get_setting::<settings::PathSettings>();
                            qontinui_runner_lib::plan_workunit_adapter::PathInputs {
                                plans_dir: p.plans_dir,
                                plans_archive_dir: p.plans_archive_dir,
                                prompts_dir: p.prompts_dir,
                            }
                        });
                    // The same call also carries the plan & prompt library body
                    // sync (plan 2026-08-10-plan-and-prompt-library-in-web
                    // Phase 2), which adds the prompts dir as a third scan root
                    // and needs the qontinui-web base. That half is ON by
                    // default, killed per machine by QONTINUI_PLAN_LIBRARY_SYNC=0,
                    // and no-ops when no web backend resolves.
                    //
                    // The backend URL passed here is the PERSISTED one, and only
                    // when web integration is enabled — deliberately NOT
                    // `api_config::get_api_base_url()`. That getter can never
                    // answer "unconfigured": it falls through to
                    // `http://127.0.0.1:8000` in debug and PROD_API_BASE_URL in
                    // release, and it already suppresses the persisted URL when
                    // web integration is OFF, so it lands on the build default
                    // precisely when the operator has said not to reach web.
                    // Feeding that into `resolve_backend_base` would defeat its
                    // "return None rather than guess" guard and point a release
                    // runner's 1,100-artifact sync at production.
                    let settings = settings::load_settings();
                    // The ladder's configured base (env, profile, persisted);
                    // `None` when nothing is configured, and a release build's
                    // refusal of a MACHINE-LOCAL persisted value is `None` too,
                    // NOT the release default: this call site's contract is
                    // "return None rather than guess", and redirecting a
                    // 1,100-artifact bulk upload to production on the strength
                    // of a value we just rejected is that guess. Build-default
                    // arms are never mapped to `Some(default)` for the same
                    // reason.
                    let persisted_backend_url =
                        crate::api_config::configured_api_base_from(&settings).map(|(url, _)| url);
                    // Name the real cause before `spawn_if_configured` warns
                    // "no backend is configured", which would be wrong when a
                    // persisted value was refused. Only gated on the sync being
                    // on (it is by default; QONTINUI_PLAN_LIBRARY_SYNC=0 stays
                    // quiet).
                    if persisted_backend_url.is_none() {
                        let (_, arm) = crate::api_config::resolve_api_base_url_from(&settings);
                        if arm == crate::api_config::ApiBaseUrlArm::BuildDefaultReleaseLoopbackRejected
                            && qontinui_runner_lib::plan_workunit_adapter::trigger::body_sync_enabled()
                        {
                            let raw = &settings.web_integration.backend_url;
                            warn!(
                                rejected_backend_url = %raw,
                                "plan library: REFUSING persisted \
                                 web_integration.backend_url '{raw}' as the body-sync \
                                 target: it is a MACHINE-LOCAL address and this is a \
                                 RELEASE build (same refusal as \
                                 api_config::resolve_api_base_url). The body sync (on by \
                                 default) will NOT run rather than guess a backend. FIX: set \
                                 web_integration.backend_url in settings.json to the \
                                 backend this runner actually paired with, then start a \
                                 new runner."
                            );
                        }
                    }
                    // The tenant-wide `plan_capture` dial. Read per cycle (a
                    // closure, not a snapshot) so an operator flipping it takes
                    // effect on the next tick rather than needing a restart.
                    let capture_gate: qontinui_runner_lib::plan_workunit_adapter::trigger::CaptureGate =
                        // Writes wait for an AUTHORITATIVE answer: the `record`
                        // default alone must not push every plan on a cold
                        // start before an explicit `off` can arrive.
                        std::sync::Arc::new(mcp::fleet_policy_poller::plan_capture_verdict);
                    // The scan-root reading is machine-scoped (one row per
                    // device on the web), so only the instance that owns shared
                    // root state publishes it — the same predicate as every
                    // other device-keyed writer. Read per report.
                    let scan_report_gate: qontinui_runner_lib::plan_workunit_adapter::trigger::ScanReportGate =
                        std::sync::Arc::new(|| {
                            fleet::machine_state_publish_allowed(crate::instance::owns_shared_root_state())
                        });
                    qontinui_runner_lib::plan_workunit_adapter::trigger::spawn_if_configured(
                        paths,
                        persisted_backend_url,
                        capture_gate,
                        scan_report_gate,
                    );
                }
                // Park this thread's runtime forever so the spawned
                // interval task keeps ticking for the runner's lifetime.
                std::future::pending::<()>().await;
            });
        })
        .map(|_| ())
        .unwrap_or_else(|e| {
            warn!(
                "fleet::heartbeat: failed to spawn dedicated OS thread ({e}). \
                 Skipping periodic heartbeat — runner still boots."
            );
        });

    // Migrate plaintext API keys to secure keychain storage
    if let Err(e) = config_facade::migrate_api_keys_to_keychain() {
        warn!("API key migration to keychain failed (non-fatal): {}", e);
    }

    // Architecture spec caching removed — all persistence now via PgDb.
    // Initialize RAGState (graceful degradation if dependencies missing)
    let rag_state = match commands::rag::RAGState::new() {
        Ok(state) => {
            info!("RAG state initialized successfully");
            Arc::new(state)
        }
        Err(e) => {
            warn!(
                "RAG initialization failed (non-fatal): {}. RAG features will be disabled.",
                e
            );
            // Create a degraded RAGState that will return errors on use
            Arc::new(commands::rag::RAGState::new_degraded())
        }
    };

    // Create broadcast channel for WebSocket event streaming
    // Capacity of 256 allows for burst events without dropping
    let (event_broadcast, _) = tokio::sync::broadcast::channel::<serde_json::Value>(256);

    // Touch-events broadcast channel for the Rust deconflicter loop
    // (§4.1 of plans/2026-05-13-coord-as-deconflicter-plan.md). The sender
    // is stashed in AppState so `claude_session::dispatcher::auto_register_file`
    // can fire on every Edit/Write; the receiver is consumed by
    // `DeconflicterLoop::start` after the Tauri app handle is available.
    // Capacity 256 mirrors the WebSocket channel — drop-on-full is fine
    // because the deconflicter is a soft advisor (missed touches degrade
    // gracefully: the next touch on the same path re-triggers).
    let (touch_events_tx, touch_events_rx) =
        tokio::sync::broadcast::channel::<crate::deconflict::TouchEvent>(256);

    // Create run recording handler for automatic workflow execution recording
    let run_recording_handler = Arc::new(RunRecordingHandler::new());

    // Create MCP client manager for calling external MCP servers
    let mcp_client_manager = mcp_client::McpClientManager::new();

    // Create instance manager for multi-instance dev workflows
    let instance_manager = Arc::new(instance_manager::InstanceManager::new(pg_db.clone()));

    // Create session manager for interactive Claude CLI sessions
    let session_manager = Arc::new(claude_session::SessionManager::new());

    // Create terminal manager for embedded PTY terminals.
    // Plan 2026-05-22-coord-native-session-coordination Phase 2 — the unified
    // Session primitive's PTY/Claude-CLI transports reach this manager via
    // `app.state::<Arc<TerminalManager>>()` inside `.setup(...)` so it stays
    // shared with the `terminal_*` Tauri commands — by design, since those
    // became coord-native in place (`commands/terminal/coord_wiring.rs`).
    let terminal_manager = Arc::new(terminal::TerminalManager::new());

    // Create shared AppState for both Tauri and MCP API
    // Create shared SDK connection for UI Bridge (shared between AppState and ApiState)
    let shared_sdk_connection = Arc::new(TokioMutex::new(
        crate::mcp::sdk_client::SdkConnectionManager::new(),
    ));

    // Headless window control — `QONTINUI_SERVER_MODE=1` now ONLY governs
    // whether the main window is created and whether Restate is auto-enabled.
    // Web-backend integration (Phase 3G) is driven entirely by the
    // persisted `WebIntegrationSettings` (with env-var overlay support in
    // `settings::load_settings`). A desktop runner can register with web
    // via the Settings UI; a headless deploy can set
    // `QONTINUI_WEB_BACKEND_URL` + `QONTINUI_RUNNER_TOKEN` and get the same
    // behavior without touching settings.
    let server_mode_is_on = launch_env.server_mode;
    let web_integration_settings = crate::settings::load_settings().web_integration.clone();
    let initial_server_mode_state: Option<crate::server_mode::ServerModeState> =
        crate::server_mode::ServerModeConfig::from_settings(&web_integration_settings).map(|cfg| {
            info!(
                "Web-backend integration enabled (backend={})",
                cfg.web_backend_url
            );
            crate::server_mode::ServerModeState::new(cfg)
        });
    if initial_server_mode_state.is_none() && !web_integration_settings.backend_url.is_empty() {
        warn!(
            "Web-integration not active (enabled={}, backend_url_empty={}) — phase events and heartbeats will NOT be reported until it is enabled with a backend URL. (A runner_token is no longer required; the relay authenticates with the device JWT.)",
            web_integration_settings.enabled,
            web_integration_settings.backend_url.is_empty(),
        );
    }
    let server_mode_state: Arc<tokio::sync::RwLock<Option<crate::server_mode::ServerModeState>>> =
        Arc::new(tokio::sync::RwLock::new(initial_server_mode_state));

    let shared_app_state = Arc::new(AppState {
        bridge_manager: TokioMutex::new(None), // Initialized in setup() when app_handle is available
        extraction_executor: Mutex::new(None), // Initialized on-demand
        sdk_connection: shared_sdk_connection.clone(),
        exploration_cancel: Arc::new(TokioMutex::new(None)),
        current_config: Mutex::new(None),
        display_processor,
        local_storage,
        video_recorder,
        event_broadcast,
        pg_db,
        run_recording_handler,
        mcp_client_manager: tokio::sync::Mutex::new(mcp_client_manager),
        error_monitor_handle: TokioMutex::new(None), // Initialized in setup()
        doctor_handle: TokioMutex::new(None),        // Initialized in setup()
        url_lock_manager: Arc::new(crate::executor::UrlLockManager::new()),
        file_registry_manager: Arc::new(crate::executor::FileRegistryManager::new()),
        file_lock_manager: Arc::new(crate::executor::FileLockManager::new()),
        touch_events_tx: touch_events_tx.clone(),
        ui_bridge_failure_tracker:
            crate::step_executor::handlers::ui_bridge::UiBridgeFailureTracker::new(),
        process_capture_manager: TokioMutex::new(None), // Initialized in setup()
        api_ready: AtomicBool::new(false),              // Set when MCP API server binds
        // Set on the first successful UI Bridge IPC round-trip; published as
        // `/health`'s `uiBridgeIpcObserved`. NOT frontend readiness.
        frontend_ready: AtomicBool::new(false),
        // 0 = no UI has ever ponged. Advanced by the `ui-bridge-pong` listener.
        ui_bridge_last_pong: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        api_port: AtomicU16::new(crate::mcp::types::get_mcp_api_port()), // Updated when server binds
        api_lan_bound: AtomicBool::new(false), // Derived from the actual bound address when server binds
        ai_pid_tracker: Arc::new(std::sync::Mutex::new(Vec::new())),
        canvas_state: Arc::new(tokio::sync::RwLock::new(
            crate::mcp::canvas::CanvasState::new(),
        )),
        orchestration_loops: std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::orchestration_loop::loop_engine::MultiLoopManager::new(),
        )),
        container_executor: TokioMutex::new(None), // Initialized via container settings when enabled
        run_cost_trackers: TokioMutex::new(std::collections::HashMap::new()),
        working_representation_cache: {
            let cache =
                Arc::new(crate::memory::working_representation::WorkingRepresentationCache::new());
            crate::memory::working_representation::WorkingRepresentationCache::set_global(
                cache.clone(),
            );
            cache
        },
        server_mode: server_mode_state.clone(),
        ui_error: Arc::new(ui_error::UiErrorState::new()),
        crash_dumps: Arc::new(crash_dumps::CrashDumpState::new()),
        usb_transport: Arc::new(tokio::sync::OnceCell::new()),
        app_registry: Arc::new(tokio::sync::OnceCell::new()),
        app_dispatcher: Arc::new(tokio::sync::OnceCell::new()),
        wrapper_state: Arc::new(tokio::sync::OnceCell::new()),
        prehydration_cache: Arc::new(
            crate::unified_workflow_executor::prehydration::PrehydrationCache::new(),
        ),
        pending_close_mode: crate::terminal::PendingCloseMode::default(),
    });
    let mcp_app_state = shared_app_state.clone();
    let mcp_rag_state = rag_state.clone();
    let heartbeat_app_state = shared_app_state.clone();
    let crash_dump_app_state = shared_app_state.clone();

    // Workstream C (Move 2B): compartment wrappers around Arc<AppState> so
    // per-module plugins can migrate from `State<Arc<AppState>>` to a scoped
    // `State<<Compartment>>`. Both forms coexist during the gradual migration.
    let bridge_compartment = commands::compartments::BridgeCompartment(shared_app_state.clone());
    let execution_compartment =
        commands::compartments::ExecutionCompartment(shared_app_state.clone());
    let integration_compartment =
        commands::compartments::IntegrationCompartment(shared_app_state.clone());
    let health_compartment = commands::compartments::HealthCompartment(shared_app_state.clone());
    let storage_compartment = commands::compartments::StorageCompartment(shared_app_state.clone());

    // Frontend log-sync store. Holds the most recent batches of logs the React
    // UI mirrors back into Rust state for HTTP API consumption. Created here
    // so it can be both `.manage()`d for the Tauri commands in
    // `commands::log_api` and exposed to the MCP HTTP server later.
    let log_api_store = commands::log_api::create_log_store();

    // Create error monitor config for later initialization
    let error_monitor_pg = shared_app_state.pg_db.clone();

    // Secondary instances (spawned by InstanceManager) must NOT use single-instance
    // plugin — it would prevent them from starting since they share the same binary.
    let is_secondary_instance = instance::is_secondary();

    boot_stage::stamp(boot_stage::BootStage::TauriBuilder);
    let mut builder = tauri::Builder::default();

    if !is_secondary_instance {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // When a second instance is launched, focus the existing window
            if let Some(window) =
                app.get_webview_window(qontinui_runner_lib::get_main_window_label())
            {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
            // Phase F.1 — single-instance plugin's `deep-link` feature flag
            // forwards `qontinui://...` URLs from the secondary launch's argv
            // to the running primary so the wake handler runs in the live
            // process instead of starting a duplicate runner.
            wake_handler::handle_args_from_secondary_instance(app.clone(), &args);
        }));
    }

    // Skip the window-state plugin for secondary instances. The plugin
    // persists `window-state.json` to a path derived from the bundle
    // identifier, which is shared by every spawned instance — so a saved
    // off-screen / minimized geometry from any prior session would be
    // restored for fresh test runners. WebView2 throttles JS execution for
    // off-screen / minimized windows, which is one of the failure modes
    // that made `spawn-test` produce runners whose UI Bridge snapshot
    // hung at "Frontend did not become ready within 10s".
    if !is_secondary_instance {
        builder = builder.plugin(tauri_plugin_window_state::Builder::default().build());
    }

    let app = builder
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        // Phase F.1 — Wake-from-web custom URL scheme (`qontinui://wake?...`)
        // and launch-on-system-startup toggle. Deep-link plugin must come
        // before `.setup(...)` so `app.deep_link().on_open_url(...)` is
        // available in the setup closure. Autostart's MacosLauncher kind is
        // platform-conditional but the API is identical on Windows/Linux.
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(ui_bridge_plugin::init())
        // All other in-app Tauri commands are app-level, never per-module
        // plugins: modules moved onto `crate::ipc_group!` are routed by
        // `ipc_registry`, the rest by the central `generate_handler!` below
        // (plan 2026-10-02-split-run-app-invoke-handler moves them all).
        //
        // Rationale: the 90-module plugin split (Workstream B of
        // REFACTOR_WAVE_3_PLAN) compiled clean but broke runtime IPC. Tauri 2
        // plugin commands are invokable only as `plugin:<name>|<cmd>` — the
        // frontend's hundreds of bare `invoke("<cmd>")` calls therefore failed
        // with "Command not found", stranding the app on "Starting API
        // server...". Tauri 2 identifier rules also reject the `qontinui_*`
        // plugin names outright (underscores disallowed in capability
        // prefixes), so the plugin shape can't be salvaged without a
        // cross-cutting rename.
        //
        // Keeping everything app-level lets the existing frontend surface work
        // unchanged, and Tauri skips the ACL check on bare commands when no
        // AppManifest is defined (`tauri-2.10.3/src/webview/mod.rs:1801-1806`).
        //
        // `ui_bridge_plugin` remains the one exception — its handler fns are
        // non-`pub`, so it stays a Tauri plugin, and the frontend reaches its
        // artifact commands over IPC (`plugin:ui-bridge|save_artifact` and its
        // siblings, through `@qontinui/ui-bridge`'s `IpcArtifactStore`).
        //
        // The remaining per-module `plugin()` fns are dead code; each is
        // deleted as its module moves onto `ipc_group!`.
        //
        // 2026-05-21 audit-trail shim — every IPC dispatch is observed once
        // before being forwarded to the macro-generated handler. We record
        // *only* the command name and a unix-millis timestamp into the bounded
        // ring buffer at `crate::tauri_command_audit`. No args, no return
        // values; the security argument for keeping credential-returning
        // commands (e.g. `get_test_auto_login`) off the UI Bridge invoke
        // allowlist is preserved — operators only learn that a command with
        // that name fired at some moment, surfaced via the runner-only
        // `GET /ui-bridge/control/tauri-command-history` endpoint
        // (see `mcp/ui_bridge/tauri_audit.rs`).
        //
        // The `generate_handler!` macro expands to `move |invoke| { … }` of
        // exact type `Fn(tauri::Invoke<tauri::Wry>) -> bool` (see
        // `tauri-macros-2.6.0/src/command/handler.rs::From<Handler>`), which
        // matches `Builder::invoke_handler`'s `F: Fn(Invoke<R>) -> bool + Send
        // + Sync + 'static` bound. Binding it to a local lets us wrap with a
        // pre-hook without forking the macro or losing per-command ACL
        // matching.
        .invoke_handler({
            // Type-annotate the binding so Rust can resolve the macro's
            // untyped closure parameter (`move |invoke| { ... }`) — without
            // the explicit `impl Fn(...) -> bool` ascription the call to
            // `invoke.message.command()` is ambiguous.
            let inner: Arc<dyn Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync> =
                Arc::new(tauri::generate_handler![
            commands::accessibility::a11y_ai_context,
            commands::accessibility::a11y_capture,
            commands::accessibility::a11y_click,
            commands::accessibility::a11y_connect,
            commands::accessibility::a11y_disconnect,
            commands::accessibility::a11y_focus,
            commands::accessibility::a11y_query,
            commands::accessibility::a11y_type_text,
            commands::accessibility::check_chrome_available,
            commands::accessibility::get_accessibility_settings,
            commands::accessibility::launch_chrome_debug,
            commands::accessibility::save_accessibility_settings,
            commands::activity_timeline::delete_activity_timeline_entry,
            commands::activity_timeline::get_activity_timeline_entry,
            commands::activity_timeline::get_activity_timeline_for_task_run,
            commands::activity_timeline::get_activity_timeline_range,
            commands::activity_timeline::get_activity_timeline_stats,
            commands::activity_timeline::get_scripted_output_stats,
            commands::activity_timeline::get_oneshot_stats,
            commands::activity_timeline::insert_activity_entry,
            commands::activity_timeline::search_activity_timeline,
            commands::activity_timeline::search_activity_timeline_filtered,
            commands::adaptive_learning::delete_curated_example,
            commands::adaptive_learning::delete_playbook_entry,
            commands::adaptive_learning::get_adaptive_learning_stats,
            commands::adaptive_learning::get_curated_examples,
            commands::adaptive_learning::get_gepa_run_detail,
            commands::adaptive_learning::get_gepa_runs,
            commands::adaptive_learning::get_learning_trends,
            commands::adaptive_learning::get_playbook_entries,
            commands::adaptive_learning::get_playbook_entry_detail,
            commands::adaptive_learning::get_template_lifecycle_history,
            commands::adaptive_learning::get_template_performance,
            commands::adaptive_learning::update_playbook_entry_status,
            commands::agentic_metrics::get_agentic_metric_aggregates,
            commands::agentic_metrics::get_agentic_scores,
            commands::agentic_metrics::get_composite_score_trend,
            commands::agentic_metrics::push_agentic_scores_to_backend,
            commands::agentic_metrics::push_latest_agentic_scores,
            commands::agentic_metrics::recompute_agentic_baselines,
            commands::ai_data::get_ai_prompts_for_viewer,
            commands::ai_data::get_consolidated_ai_output,
            commands::ai_data::get_contexts_for_viewer,
            commands::ai_data::get_jsonl_logs_summary,
            commands::ai_data::get_loaded_config_for_viewer,
            commands::ai_data::get_screenshots_for_viewer,
            commands::ai_data::get_task_run_api_requests_from_db,
            commands::ai_data::get_task_run_awas_steps_from_db,
            commands::ai_data::get_task_run_context,
            commands::ai_data::get_task_run_events_from_db,
            commands::ai_data::get_task_run_for_viewer,
            commands::ai_data::get_task_run_migrated_logs_summary,
            commands::ai_data::get_task_run_playwright_results_from_db,
            commands::ai_data::get_task_run_screenshots_from_db,
            commands::ai_data::get_task_run_verification_results_from_db,
            commands::ai_data::get_task_runs_for_viewer,
            commands::ai_data::get_text_logs_summary,
            commands::ai_data::read_jsonl_logs_for_task_run,
            commands::ai_data::read_jsonl_logs_for_viewer,
            commands::ai_data::read_text_logs_for_viewer,
            commands::ai_data::reopen_task_run,
            commands::ai_generation::explore_flow_step,
            commands::ai_generation::generate_api_request_with_ai,
            commands::ai_generation::generate_context_with_ai,
            commands::ai_generation::generate_element_ai_description,
            commands::ai_generation::generate_task_prompt_with_ai,
            commands::ai_generation::generate_test_and_agentic_step,
            commands::ai_generation::suggest_exploration_strategy_with_ai,
            commands::ai_session::close_ai_session,
            commands::ai_session::commit_session_progress,
            commands::ai_session::create_ai_session,
            coord_drain_state::coord_drain_state_get,
            os_health::os_health_get,
            commands::operator_doors::operator_run_prompt,
            commands::operator_doors::operator_run_unified_workflow,
            commands::operator_doors::operator_execute_inline_workflow,
            commands::operator_doors::operator_run_composed_workflow,
            commands::operator_doors::operator_generate_unified_workflow_async,
            commands::operator_doors::operator_resume_task_run,
            commands::operator_doors::scheduler_run_task_now,
            mcp::steward::steward_start,
            commands::ai_session::generate_workflow_from_session,
            commands::ai_session::get_ai_output,
            commands::ai_session::get_ai_session_state,
            commands::ai_session::get_session_commit_state,
            commands::ai_session::interrupt_ai_session,
            commands::ai_session::list_ai_sessions,
            commands::ai_session::promote_session_to_worktree,
            commands::ai_session::recent_session_touched_files,
            commands::ai_session::rename_ai_session,
            commands::ai_session::send_user_message,
            commands::ai_settings::check_accounts_usage,
            commands::ai_settings::check_claude_cli_auth,
            commands::ai_settings::delete_ai_api_key_command,
            commands::ai_settings::get_agentic_settings,
            commands::ai_settings::get_ai_settings,
            commands::ai_settings::get_claude_accounts,
            commands::ai_settings::get_provider_circuit_states,
            commands::ai_settings::get_wsv_settings,
            commands::ai_settings::has_ai_api_key,
            commands::ai_settings::list_wsv_disagreements,
            commands::ai_settings::refresh_claude_cli_auth,
            commands::ai_settings::reset_provider_circuit,
            commands::ai_settings::save_agentic_settings,
            commands::ai_settings::save_ai_api_key_command,
            commands::ai_settings::save_ai_settings,
            commands::ai_settings::save_gemini_settings,
            commands::ai_settings::save_wsv_settings,
            commands::ai_settings::switch_claude_account,
            commands::ai_settings::test_ai_connection,
            commands::ai_settings::test_wsv_connection,
            commands::auth::check_auth_status,
            commands::auth::device_jwt_present,
            commands::auth::get_access_token_for_websocket,
            commands::auth::get_coord_device_token,
            commands::auth::get_api_port,
            commands::auth::get_device_info,
            commands::auth::get_user_projects,
            commands::auth::is_api_ready,
            commands::auth::get_runner_tier,
            commands::auth::kick_device_jwt_refresher_cmd,
            commands::auth::get_coord_credential_posture,
            commands::auth::get_recovery_warning,
            commands::auth::get_binding_gap_asks,
            commands::auth::logout,
            commands::auth::qontinui_sign_out,
            commands::auth::reset_credential_store,
            commands::auth::sign_out_full,
            commands::auth::set_runner_tier,
            commands::auth::promote_runner_tier_to_account,
            commands::auth::cognito_sign_in,
            commands::auth::cognito_sign_in_password,
            commands::auth::cognito_pending_sign_in,
            commands::auth::cognito_cancel_sign_in,
            commands::autostart::get_autostart_enabled,
            commands::autostart::set_autostart_enabled,
            commands::backup::export_all_data,
            commands::backup::get_export_summary,
            commands::backup::get_import_preview,
            commands::backup::import_all_data,
            commands::checkpoint_browser::add_sample_checkpoints,
            commands::checkpoint_browser::clear_all_checkpoints,
            commands::checkpoint_browser::compare_orchestrator_checkpoints,
            commands::checkpoint_browser::complete_replay_session,
            commands::checkpoint_browser::create_orchestrator_checkpoint,
            commands::checkpoint_browser::delete_orchestrator_checkpoint,
            commands::checkpoint_browser::fail_replay_session,
            commands::checkpoint_browser::find_checkpoints_by_tag,
            commands::checkpoint_browser::get_checkpoint_count,
            commands::checkpoint_browser::get_checkpoint_stats,
            commands::checkpoint_browser::get_checkpoint_task_ids,
            commands::checkpoint_browser::get_checkpoints_count,
            commands::checkpoint_browser::get_checkpoints_filtered,
            commands::checkpoint_browser::get_checkpoints_paginated,
            commands::checkpoint_browser::get_latest_checkpoint,
            commands::checkpoint_browser::get_orchestrator_checkpoint,
            commands::checkpoint_browser::get_replay_lineage,
            commands::checkpoint_browser::get_task_lineage_info,
            commands::checkpoint_browser::list_active_replay_sessions,
            commands::checkpoint_browser::list_orchestrator_checkpoints,
            commands::checkpoint_browser::register_task_for_lineage,
            commands::checkpoint_browser::replay_from_checkpoint,
            commands::checkpoint_browser::start_replay_session,
            commands::checkpoints::checkpoint_delete,
            commands::checkpoints::checkpoint_get,
            commands::checkpoints::checkpoint_history,
            commands::checkpoints::checkpoint_list_active,
            commands::checkpoints::checkpoint_save,
            commands::checkpoints::checkpoint_status,
            commands::checkpoints::setting_get,
            commands::checkpoints::setting_set,
            commands::checkpoints::settings_get_all,
            commands::checks::create_check,
            commands::checks::create_check_group,
            commands::checks::delete_check,
            commands::checks::delete_check_group,
            commands::checks::detect_project_check_suggestions,
            commands::checks::execute_check_by_id,
            commands::checks::execute_check_group,
            commands::checks::execute_code_check,
            commands::checks::execute_code_check_suite,
            commands::checks::get_check,
            commands::checks::get_check_group,
            commands::checks::get_check_results,
            commands::checks::get_check_tool_info,
            commands::checks::get_checks_in_group,
            commands::checks::list_check_groups,
            commands::checks::list_checks,
            commands::checks::repair_check_group_associations,
            commands::checks::set_checks_in_group,
            commands::checks::update_check,
            commands::checks::update_check_group,
            commands::chunk_labels::delete_chunk_label,
            commands::chunk_labels::list_chunk_labels,
            commands::chunk_labels::upsert_chunk_label,
            commands::claims::claims_acquire,
            commands::claims::claims_release,
            commands::claims::claims_steal,
            commands::clipboard::share_file_to_mobile,
            commands::clipboard::share_to_mobile,
            commands::clipboard::clipboard_write_text,
            commands::clipboard::clipboard_read_text,
            commands::coord_sync_settings::get_coord_sync_settings,
            commands::coord_sync_settings::save_coord_sync_settings,
            commands::coord_sync_settings::get_session_metadata_sync_settings,
            commands::coord_sync_settings::save_session_metadata_sync_settings,
            commands::remote_attach::remote_attach_preference_get,
            commands::remote_attach::remote_attach_preference_set,
            commands::remote_attach::terminal_attach_remote,
            commands::remote_attach::terminal_remote_identities,
            commands::remote_attach::terminal_remote_history_load,
            commands::remote_attach::terminal_remote_interactivity,
            commands::remote_attach::remote_interactivity_probe,
            commands::remote_end::remote_session_end,
            commands::operator_remote_end::operator_remote_session_end,
            commands::sessions_settings::finished_session_close_get,
            commands::sessions_settings::finished_session_close_set,
            commands::remote_create::remote_create_preference_get,
            commands::remote_create::remote_create_preference_set,
            commands::remote_create::remote_create_preference_reconcile,
            commands::remote_create::terminal_create_remote,
            commands::command_interpreter::command_interpret,
            commands::comparison::get_comparison_status,
            commands::comparison::list_comparisons,
            commands::comparison::start_comparison,
            commands::config::build_ai_launch_command,
            commands::config::build_ai_resume_command,
            commands::config::get_auto_load_last_config,
            commands::config::get_claude_account_launch_commands,
            commands::config::get_claude_config_dirs,
            commands::config::get_claude_default_launch_command,
            commands::config::get_claude_session_permission,
            commands::config::get_model_gateway,
            commands::config::get_current_configuration,
            commands::config::get_include_summary_step_by_default,
            commands::config::get_last_config_path,
            commands::config::get_workspace_paths,
            commands::config::load_configuration,
            commands::config::save_auto_load_last_config,
            commands::config::save_claude_account_launch_commands,
            commands::config::save_claude_config_dirs,
            commands::config::save_claude_default_launch_command,
            commands::config::save_claude_session_permission,
            commands::config::save_model_gateway,
            commands::config::save_include_summary_step_by_default,
            commands::config::save_last_monitor_index,
            commands::config::save_last_monitor_indices,
            commands::config::save_last_workflow_id,
            commands::container_settings::check_docker_status,
            commands::container_settings::get_container_settings,
            commands::container_settings::update_container_settings,
            commands::context::create_context,
            commands::context::delete_context,
            commands::context::evaluate_auto_include,
            commands::context::get_all_contexts,
            commands::context::get_builtin_contexts_cmd,
            commands::context::get_context,
            commands::context::get_context_categories,
            commands::context::record_context_usage,
            commands::context::search_contexts,
            commands::context::set_context_enabled,
            commands::context::update_context,
            commands::cost_dashboard::get_active_budget_status,
            commands::cost_dashboard::get_cost_dashboard,
            crash_dumps::dismiss_recent_crash,
            coord_doctor_cmd::coord_doctor_run,
            coord_doctor_cmd::coord_doctor_text,
            config_report_cmd::config_report_run,
            config_report_cmd::config_report_text,
            commands::dag_workflows::export_dag_workflow,
            commands::dag_workflows::import_dag_workflow,
            commands::dag_workflows::import_dag_workflows_from_project,
            commands::dag_workflows::respond_dag_approval,
            commands::dag_workflows::validate_dag_workflow,
            commands::database::explain_query_plan,
            commands::database::get_database_stats,
            commands::database::optimize_database,
            commands::dataset::package_dataset,
            commands::dataset::scan_local_images,
            commands::debug::get_debug_settings,
            commands::debug::set_debug_settings,
            commands::dev_findings::dev_seed_finding,
            commands::dev_findings::is_dev_endpoints_enabled,
            commands::devenv_enroll::devenv_enroll,
            commands::devenv_enroll::devenv_enroll_status,
            commands::devenv_enroll::devenv_install_cli_path,
            // Session coord-identity delivery gate (plan 2026-07-17 §6) — the
            // Settings opt-in that puts the persistent identity shim on PATH so
            // BARE terminals can request coord device identity. Reversible.
            commands::session_identity::session_identity_status,
            commands::session_identity::session_identity_install,
            commands::session_identity::session_identity_uninstall,
            commands::discoveries::clear_discovery,
            commands::discoveries::clear_failed_discoveries,
            commands::discoveries::get_discovery_summary,
            commands::discoveries::get_discovery_sync_status,
            commands::discoveries::get_pending_discoveries_cmd,
            commands::discoveries::sync_discoveries,
            commands::doctor::doctor_get_status,
            doctor::commands::stop_process_by_pid,
            commands::durable_execution::get_iteration_commits,
            commands::durable_execution::get_iteration_diffs,
            commands::durable_execution::get_phase_results,
            commands::durable_execution::list_replay_points,
            commands::durable_execution::replay_workflow,
            commands::durable_execution::rollback_workflow_to_iteration,
            error_monitor::commands::acknowledge_all_errors,
            error_monitor::commands::acknowledge_error,
            error_monitor::commands::get_debug_context,
            error_monitor::commands::get_debug_context_for_ai,
            error_monitor::commands::get_error_event,
            error_monitor::commands::get_error_recurrence_history,
            error_monitor::commands::get_error_summary,
            error_monitor::commands::get_recent_errors,
            error_monitor::commands::get_unresolved_errors,
            error_monitor::commands::has_actionable_errors,
            error_monitor::commands::ignore_error,
            error_monitor::commands::link_error_to_finding,
            error_monitor::commands::open_error_in_editor,
            error_monitor::commands::query_error_events,
            error_monitor::commands::resolve_error,
            error_monitor::commands::search_errors,
            error_monitor::commands::update_error_status,
            error_monitor::workflow::check_fixable_errors,
            commands::event_search::search_events,
            commands::execution::bridge_execution::get_bridge_info,
            commands::execution::bridge_execution::list_bridges,
            commands::execution::bridge_execution::run_workflow_on_bridge,
            commands::execution::bridge_execution::transfer_gui_lock,
            commands::execution::executor_status::get_executor_status,
            commands::execution::executor_status::get_input_validation_status,
            commands::execution::executor_status::get_monitors,
            commands::execution::executor_status::set_input_capture_enabled,
            commands::execution::python_executor::start_python_executor,
            commands::execution::python_executor::stop_python_executor,
            commands::execution::python_executor::update_capture_settings,
            commands::execution::system_ops::check_for_updates,
            commands::execution::system_ops::handle_error,
            commands::execution::system_ops::install_update,
            commands::execution::system_ops::open_folder,
            commands::execution::workflow_execution::get_resolved_initial_states,
            commands::execution::workflow_execution::get_workflow_required_screens,
            commands::execution::workflow_execution::pause_execution,
            commands::execution::workflow_execution::resume_execution,
            commands::execution::workflow_execution::start_execution,
            commands::execution::workflow_execution::stop_execution,
            commands::execution_reporting::complete_execution_run,
            commands::execution_reporting::create_execution_run,
            commands::execution_reporting::report_action_executions,
            commands::execution_reporting::report_execution_issues,
            commands::execution_reporting::upload_execution_screenshot,
            commands::execution_variables::get_execution_variables_settings,
            commands::execution_variables::get_resolved_execution_context,
            commands::execution_variables::save_execution_variables_settings,
            commands::execution_variables::test_env_var,
            commands::extraction::create_extraction_session,
            commands::extraction::export_state_structure,
            commands::extraction::export_training_data,
            commands::extraction::get_extraction_status,
            commands::extraction::get_project_extractions,
            commands::extraction::list_extractions,
            commands::extraction::request_extraction_screenshot,
            commands::extraction::start_vision_extraction,
            commands::extraction::start_web_extraction,
            commands::extraction::stop_web_extraction,
            commands::extraction::update_extraction_session,
            commands::extraction::upload_extraction_annotations,
            commands::extraction::upload_state_structure,
            commands::file_browser::browse_directory,
            commands::file_browser::get_safe_browse_roots,
            commands::file_browser::read_file_content,
            commands::findings::get_finding_by_id,
            commands::findings::get_findings_by_status_cmd,
            commands::findings::get_findings_summary,
            commands::findings::get_task_findings,
            commands::findings::list_task_knowledge_cmd,
            commands::findings::provide_finding_response,
            commands::findings::resolve_finding,
            commands::findings::update_finding,
            commands::fleet_sessions::fleet_sessions_list,
            commands::flow::add_sample_flow,
            commands::flow::cancel_flow_execution,
            commands::flow::compare_flow_versions,
            commands::flow::create_flow_version,
            commands::flow::create_sample_flow,
            commands::flow::delete_flow,
            commands::flow::delete_flow_version,
            commands::flow::export_flow_json,
            commands::flow::export_flow_yaml,
            commands::flow::export_flows_bulk,
            commands::flow::get_flow,
            commands::flow::get_flow_execution,
            commands::flow::get_flow_executions_count,
            commands::flow::get_flow_executions_filtered,
            commands::flow::get_flow_executions_paginated,
            commands::flow::get_flow_version,
            commands::flow::get_flows_by_tag,
            commands::flow::get_latest_flow_version,
            commands::flow::import_flow_json,
            commands::flow::import_flow_yaml,
            commands::flow::import_flows_bulk,
            commands::flow::list_flow_executions,
            commands::flow::list_flow_versions,
            commands::flow::list_flows,
            commands::flow::pause_flow_execution,
            commands::flow::provide_flow_input,
            commands::flow::restore_flow_version,
            commands::flow::resume_flow_execution,
            commands::flow::run_flow_execution,
            commands::flow::save_flow,
            commands::flow::start_flow_execution,
            commands::flow::step_flow_execution,
            commands::flow::step_into_flow,
            commands::flow::validate_flow,
            commands::global_log_sources::add_global_log_source,
            commands::global_log_sources::create_global_log_source_profile,
            commands::global_log_sources::delete_global_log_source,
            commands::global_log_sources::delete_global_log_source_profile,
            commands::global_log_sources::find_log_sources_with_ai,
            commands::global_log_sources::get_global_log_sources,
            commands::global_log_sources::migrate_project_sources_to_global,
            commands::global_log_sources::save_global_log_sources,
            commands::global_log_sources::select_log_sources_for_context,
            commands::global_log_sources::set_default_log_source_profile,
            commands::global_log_sources::set_log_source_ai_selection_mode,
            commands::global_log_sources::update_global_log_source,
            commands::global_log_sources::update_global_log_source_profile,
            commands::helper_tasks::get_helper_answers,
            commands::helper_tasks::get_helper_tasks_settings,
            commands::helper_tasks::save_helper_tasks_settings,
            commands::hooks::create_hook,
            commands::hooks::delete_hook,
            commands::hooks::get_all_hooks,
            commands::hooks::get_hook,
            commands::hooks::reorder_hooks,
            commands::hooks::set_hook_enabled,
            commands::hooks::test_hook,
            commands::hooks::update_hook,
            commands::instances::delete_runner_instance,
            commands::instances::get_runner_identity,
            commands::instances::get_runner_instances,
            commands::instances::get_temp_spawn_placements,
            commands::instances::launch_runner_instance,
            commands::instances::list_monitors_for_placement,
            commands::instances::list_repo_worktrees,
            commands::instances::preview_spawn_placement,
            commands::instances::save_runner_instance,
            commands::instances::set_temp_spawn_placements,
            commands::instances::stop_runner_instance,
            commands::interaction::get_interaction_recording_status,
            commands::interaction::start_interaction_recording,
            commands::interaction::stop_interaction_recording,
            commands::issues::sync_issues_to_backend,
            commands::known_issues::create_known_issue,
            commands::known_issues::create_pattern_template,
            commands::known_issues::delete_known_issue,
            commands::known_issues::export_known_issues,
            commands::known_issues::find_issues_for_spec,
            commands::known_issues::import_known_issues,
            commands::known_issues::list_known_issues,
            commands::known_issues::list_pattern_templates,
            commands::known_issues::resolve_known_issue,
            commands::known_issues::update_known_issue,
            commands::learning::add_sample_learning_data,
            commands::learning::analyze_learning_data,
            commands::learning::clear_learning_data,
            commands::learning::export_learning_data,
            commands::learning::get_best_strategy,
            commands::learning::get_current_running_task,
            commands::learning::get_feedback_for_context,
            commands::learning::get_learning_dashboard_data,
            commands::learning::get_learning_insights,
            commands::learning::get_learning_outcomes_count,
            commands::learning::get_learning_outcomes_filtered,
            commands::learning::get_learning_outcomes_paginated,
            commands::learning::get_learning_patterns,
            commands::learning::get_learning_stats_by_date_range,
            commands::learning::get_learning_stats_summary,
            commands::learning::get_learning_summary,
            commands::learning::get_most_recent_task_with_checkpoints,
            commands::learning::get_recent_tasks_with_outcomes,
            commands::learning::import_learning_data,
            commands::learning::record_task_outcome,
            commands::library_sync::sync_api_requests_to_backend,
            commands::library_sync::sync_check_groups_to_backend,
            commands::library_sync::sync_checks_to_backend,
            commands::library_sync::sync_contexts_to_backend,
            commands::library_sync::sync_library_to_backend,
            commands::library_sync::sync_macros_to_backend,
            commands::library_sync::sync_prompt_snippets_to_backend,
            commands::library_sync::sync_shell_commands_to_backend,
            commands::lock_yield_policy_settings::get_lock_yield_policy_settings,
            commands::lock_yield_policy_settings::save_lock_yield_policy_settings,
            commands::logging::append_ai_output_log,
            commands::logging::append_render_log,
            commands::logging::clear_ai_output_log,
            commands::logging::clear_all_run_history,
            commands::logging::clear_render_log,
            commands::logging::delete_session_checkpoints,
            commands::logging::get_ai_output_log_path_cmd,
            commands::logging::get_render_log_path_cmd,
            commands::logging::list_session_checkpoints,
            commands::logging::load_ai_output_log,
            commands::logging::load_render_log,
            commands::log_api::clear_log_api_store,
            commands::log_api::sync_action_logs,
            commands::log_api::sync_ai_output_logs,
            commands::log_api::sync_all_logs,
            commands::log_api::sync_general_logs,
            commands::log_api::sync_image_logs,
            commands::log_api::sync_issues,
            commands::log_api::sync_project_logs,
            commands::log_api::sync_rag_logs,
            commands::looping_agents::looping_agents_list,
            commands::looping_agents::looping_agent_status,
            commands::looping_agents::looping_agent_set_enabled,
            commands::mcp::call_mcp_tool,
            commands::mcp::connect_mcp_server,
            commands::mcp::create_mcp_server,
            commands::mcp::delete_mcp_server,
            commands::mcp::disconnect_mcp_server,
            commands::mcp::get_mcp_server,
            commands::mcp::get_mcp_server_status,
            commands::mcp::get_mcp_servers_status,
            commands::mcp::get_task_run_mcp_calls,
            commands::mcp::list_mcp_server_tools,
            commands::mcp::list_mcp_servers,
            commands::mcp::update_mcp_server,
            commands::mobile::capture_mobile_feedback,
            commands::mobile::capture_mobile_logcat,
            commands::mobile::capture_mobile_screenshot,
            commands::mobile::create_mobile_log,
            commands::mobile::create_mobile_state,
            commands::mobile::delete_mobile_data,
            commands::mobile::get_latest_mobile_state,
            commands::mobile::get_mobile_errors,
            commands::mobile::get_mobile_logs,
            commands::mobile::get_mobile_states,
            commands::mobile::list_mobile_devices,
            commands::mobile_settings::get_mobile_settings,
            commands::mobile_settings::save_mobile_settings,
            commands::new_project::check_project_name,
            commands::new_project::create_new_project,
            commands::new_project::github_oauth_status,
            orchestration_loop::commands::get_multi_orchestration_loop_status,
            orchestration_loop::commands::get_orchestration_loop_status,
            orchestration_loop::commands::signal_orchestration_restart,
            orchestration_loop::commands::signal_orchestration_restart_by_id,
            orchestration_loop::commands::start_multi_orchestration_loop,
            orchestration_loop::commands::start_orchestration_loop,
            orchestration_loop::commands::stop_all_orchestration_loops,
            orchestration_loop::commands::stop_orchestration_loop,
            orchestration_loop::commands::stop_orchestration_loop_by_id,
            orchestration_loop::commands::start_orchestration_run,
            orchestration_loop::commands::stop_orchestration_run,
            orchestration_loop::commands::orchestration_run_status,
            orchestration_loop::commands::list_orchestration_runs,
            commands::orchestration_loop_configs::ol_delete_config,
            commands::orchestration_loop_configs::ol_get_config,
            commands::orchestration_loop_configs::ol_list_configs,
            commands::orchestration_loop_configs::ol_save_config,
            commands::orchestration_loop_configs::ol_toggle_favorite,
            commands::orchestration_loop_configs::ol_update_config,
            commands::otel_settings::get_otel_settings,
            commands::otel_settings::update_otel_settings,
            commands::performance_metrics::get_action_performance,
            commands::performance_metrics::get_element_resolution_metrics,
            commands::performance_metrics::get_performance_dashboard,
            commands::performance_metrics::get_success_rate_trend,
            commands::performance_metrics::get_transition_reliability,
            commands::playwright_settings::delete_playwright_test_password,
            commands::playwright_settings::get_playwright_settings,
            commands::playwright_settings::has_playwright_test_password,
            commands::playwright_settings::save_playwright_settings,
            process_capture::commands::delete_process_config,
            process_capture::commands::get_managed_processes,
            process_capture::commands::get_process_configs,
            process_capture::commands::get_process_log_context,
            process_capture::commands::get_process_output,
            process_capture::commands::get_process_session_output_from_db,
            process_capture::commands::get_process_sessions_from_db,
            process_capture::commands::rebuild_and_restart_process,
            process_capture::commands::restart_managed_process,
            process_capture::commands::save_process_config,
            process_capture::commands::search_process_logs,
            process_capture::commands::start_all_managed_processes,
            process_capture::commands::start_managed_process,
            process_capture::commands::stop_all_managed_processes,
            process_capture::commands::stop_managed_process,
            prompt_library::list_prompt_templates,
            commands::coord_mode::get_coord_mode,
            commands::deconflict::list_overlapping_intents,
            commands::deconflict::resolve_escalation,
            commands::knowledge::search_knowledge,
            commands::project_logs::append_project_log,
            commands::project_logs::delete_project_config,
            commands::project_logs::get_project_directories,
            commands::project_logs::get_project_log_config,
            commands::project_logs::list_project_configs,
            commands::project_logs::read_log_source,
            commands::project_logs::read_project_logs,
            commands::project_logs::save_project_log_config,
            commands::rag::delete_rag_config,
            commands::rag::get_rag_config,
            commands::rag::get_rag_embedding_status,
            commands::rag::get_rag_storage_usage,
            commands::rag::import_rag_config,
            commands::rag::list_rag_configs,
            commands::rag::search_rag_elements,
            commands::rag::search_rag_elements_semantic,
            commands::rag::start_rag_processing,
            commands::recap::get_task_run_recap,
            commands::regression::get_recent_diagnoses_for_suite,
            commands::regression::get_regression_suite_by_id,
            commands::regression::list_regression_runs_for_suite,
            commands::regression::list_regression_suites,
            commands::regression::query_assertion_executions_for_suite,
            commands::regression::record_assertion_executions_batch,
            commands::regression::record_regression_diagnosis,
            commands::regression::record_regression_run,
            commands::regression::save_regression_suite,
            commands::resource_guard_settings::get_ci_node_settings,
            commands::resource_guard_settings::get_session_guard_settings,
            commands::resource_guard_settings::save_ci_node_settings,
            commands::resource_guard_settings::save_session_guard_settings,
            repo_detection::register_repo_with_coord,
            repo_detection::tenant_for_repo,
            commands::project_preview::close_project_preview,
            commands::project_preview::open_project_preview,
            commands::saved_projects::add_saved_project,
            commands::saved_projects::bind_project_processes,
            commands::saved_projects::discover_projects,
            commands::saved_projects::list_saved_projects,
            commands::saved_projects::project_snapshot,
            commands::saved_projects::remove_saved_project,
            commands::saved_projects::save_saved_projects,
            commands::saved_projects::set_project_front_page,
            commands::saved_projects::autoconfigure_project,
            commands::saved_projects::set_project_pinned,
            commands::saved_projects::set_project_terminal_page,
            commands::screenshot::capture_and_upload_screenshot,
            commands::screenshot::capture_screenshot,
            commands::screenshot::capture_screenshot_via_python,
            commands::screenshot::get_screenshot_monitors,
            commands::screenshots::list_screenshots,
            commands::performance_settings::get_performance_settings,
            commands::performance_settings::save_performance_settings,
            commands::cost_budget_settings::get_cost_budget_settings,
            commands::cost_budget_settings::save_cost_budget_settings,
            commands::path_settings::get_path_settings,
            commands::path_settings::save_path_settings,
            commands::script_emitter::emit_extraction_script,
            commands::script_emitter::emit_scripted_output_event,
            commands::scripted_output_settings::get_scripted_output_settings,
            commands::scripted_output_settings::save_scripted_output_settings,
            commands::security_settings::get_security_profiles,
            commands::security_settings::get_security_settings,
            commands::security_settings::update_security_settings,
            commands::self_healing_settings::delete_self_healing_api_key,
            commands::self_healing_settings::get_self_healing_settings,
            commands::self_healing_settings::has_self_healing_api_key,
            commands::self_healing_settings::save_self_healing_api_key,
            commands::self_healing_settings::save_self_healing_settings,
            // Plan 2026-05-22-coord-native-session-coordination Phase 2 —
            // unified Session primitive commands (coexist with legacy
            // `terminal_*` and `ai_session_*` until Phase 4 frontend cutover).
            commands::session::session_close,
            commands::session::session_describe,
            commands::session::session_focus,
            commands::session::session_list,
            commands::session::session_start,
            commands::session::session_steal,
            // Plan 2026-05-23-coord-native-sessions-phase-7-10 §Phase 7 —
            // "Continue elsewhere" cross-machine handoff trigger.
            commands::session::session_handoff,
            // Terminal zone-header SESSION-INFO dropdown (plan
            // 2026-08-16-runner-session-info-dropdown-and-restore-verification
            // D1) — the ONE read that returns identity ⨝ live-registry overlay
            // ⨝ PR ledger in a single shot, so the panel can never render a
            // partially-loaded (and therefore ambiguous) state.
            //
            // The PR ledger is RUNNER-LOCAL Postgres (`project.session_prs`,
            // written by `session_pr_reconciler` from the `Session-Id:` git
            // trailer) — NOT a coord proxy. The predecessor command registered
            // here, `session_prs_get`, carried a comment claiming it was
            // "proxied from coord's GET /pr-merge/session/:id/prs"; it never
            // was, and coord's session→PR map is empty for interactive
            // operator sessions, which is the whole reason this projection
            // exists. That command had no frontend caller left (its hook
            // `useSessionPrs.ts` was deleted when this dropdown subsumed it)
            // and has been deleted rather than deprecated.
            commands::session_info::session_info_get,
            // Plan 2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search
            // Phase 4: the Session Manager's query facts — one batched info
            // listing (the Tauri twin of `GET /control/sessions/info`), the
            // transcript full-text search behind `text:`, and coord's PR CI
            // state for the hover card.
            commands::session_info_list::session_info_list,
            commands::transcript_search::transcript_search,
            commands::pr_ci_state::coord_pr_ci_states,
            // Plan 2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search
            // Phase 3: the Session Manager's Close (through graceful_exit only).
            // Move to page is `commands::terminal::terminal_set_page`.
            commands::session_close::terminal_graceful_close,
            commands::session_org::session_org_get,
            commands::session_org::session_org_apply,
            // Plan 2026-05-22-coord-native-session-coordination §D12 / Phase 4 —
            // active tenant resolver for the frontend TenantContext.
            commands::tenant::get_active_tenant,
            commands::tenant::get_tenant_slugs,
            commands::tenant::set_active_tenant,
            commands::setup_wizard::check_setup_completed,
            commands::setup_wizard::complete_setup,
            commands::setup_wizard::detect_project_framework_for_setup,
            commands::setup_wizard::discover_claude_config_dirs,
            commands::setup_wizard::add_claude_config_dirs_from_setup,
            commands::setup_wizard::github_clone_repo,
            commands::setup_wizard::github_connect_url,
            commands::setup_wizard::github_list_repos,
            commands::setup_wizard::save_ai_provider_from_setup,
            commands::setup_wizard::save_dev_services_from_setup,
            commands::setup_wizard::save_log_sources_from_setup,
            commands::setup_wizard::scan_workspace_for_setup,
            commands::setup_wizard::suggest_dev_services_for_setup,
            commands::setup_wizard::suggest_log_sources_for_setup,
            commands::setup_wizard::suggest_process_configs_for_setup,
            commands::setup_wizard::suggest_workspace_sources_for_setup,
            commands::shell_commands::create_shell_command,
            commands::shell_commands::delete_shell_command,
            commands::shell_commands::execute_shell_command,
            commands::shell_commands::generate_shell_command_with_ai,
            commands::shell_commands::get_shell_command,
            commands::shell_commands::get_shell_command_categories,
            commands::shell_commands::get_shell_command_results,
            commands::shell_commands::list_shell_commands,
            commands::shell_commands::set_shell_command_enabled,
            commands::shell_commands::update_shell_command,
            commands::page_spec_store::delete_page_spec,
            commands::page_spec_store::load_user_specs,
            commands::page_spec_store::save_page_spec,
            commands::spec_drift::scan_spec_drift,
            spec_experimentation::commands::analyze_cross_page_consistency,
            spec_experimentation::commands::analyze_spec_element_coverage,
            spec_experimentation::commands::analyze_spec_freshness,
            spec_experimentation::commands::detect_broken_spec_assertions,
            spec_experimentation::commands::diff_spec_json,
            spec_experimentation::commands::diff_spec_versions,
            spec_experimentation::commands::extract_spec_compliance,
            spec_experimentation::commands::get_spec_accuracy_results,
            spec_experimentation::commands::get_spec_compliance_history,
            spec_experimentation::commands::get_spec_compliance_summary,
            spec_experimentation::commands::get_spec_version_history,
            spec_experimentation::commands::get_specs_needing_attention,
            spec_experimentation::commands::run_spec_mutation_test,
            spec_experimentation::commands::snapshot_current_spec,
            commands::spec_sync_state::push_spec_sync_state,
            commands::state_explorer::clear_exploration_history,
            commands::state_explorer::get_exploration_analysis_prompt,
            commands::state_explorer::get_exploration_history,
            commands::state_explorer::get_exploration_report,
            commands::state_explorer::get_exploration_strategies,
            commands::state_explorer::preview_exploration_plan,
            commands::state_explorer::start_exploration,
            commands::state_machine::clear_action_log,
            commands::state_machine::get_action_log_view,
            commands::state_machine_configs::sm_audit_capture_screenshot_bounds,
            commands::state_machine_configs::sm_backfill_capture_screenshot_dimensions,
            commands::state_machine_configs::sm_create_config,
            commands::state_machine_configs::sm_create_state,
            commands::state_machine_configs::sm_create_transition,
            commands::state_machine_configs::sm_delete_capture_screenshots,
            commands::state_machine_configs::sm_delete_config,
            commands::state_machine_configs::sm_delete_state,
            commands::state_machine_configs::sm_delete_transition,
            commands::state_machine_configs::sm_generate_static,
            commands::state_machine_configs::sm_get_capture_screenshot_image,
            commands::state_machine_configs::sm_get_capture_screenshots,
            commands::state_machine_configs::sm_get_config,
            commands::state_machine_configs::sm_get_thumbnails,
            commands::state_machine_configs::sm_import_config,
            commands::state_machine_configs::sm_list_configs,
            commands::state_machine_configs::sm_move_pending_screenshots,
            commands::state_machine_configs::sm_save_capture_screenshots,
            commands::state_machine_configs::sm_save_thumbnails,
            commands::state_machine_configs::sm_update_config,
            commands::state_machine_configs::sm_update_state,
            commands::state_machine_configs::sm_update_transition,
            commands::step_outputs::collect_step_outputs,
            commands::step_outputs::get_step_outputs_for_test_builder,
            commands::storage::clear_all_storage,
            commands::storage::delete_old_sessions,
            commands::storage::get_local_storage_usage,
            commands::storage::get_storage_paths,
            commands::storage::load_findings_data,
            commands::storage::read_image_as_base64,
            commands::storage::save_findings_data,
            commands::storage::save_screenshot_to_disk,
            commands::storage::save_video_to_disk,
            commands::subagent::analyze_with_subagent,
            commands::task_sync::full_sync_ai_task,
            commands::task_sync::sync_ai_findings,
            commands::task_sync::sync_ai_session_ended,
            commands::task_sync::sync_ai_session_started,
            commands::task_sync::sync_ai_task_completed,
            commands::task_sync::sync_ai_task_created,
            commands::task_sync::sync_all_pending_ai_tasks,
            commands::task_sync::sync_deferred_questions,
            commands::terminal::terminal_ack,
            commands::terminal::terminal_cleanup_scrollback,
            commands::terminal::terminal_cli_profiles,
            commands::cli_availability::cli_profile_availability,
            commands::session_failure::terminal_failures,
            commands::session_failure::terminal_report_resume_failure,
            commands::session_failure::terminal_report_resume_verified,
            commands::session_failure::terminal_failure_dismiss,
            commands::structured_session::create_structured_session,
            commands::structured_session::respond_session_permission,
            commands::structured_session::session_pending_permissions,
            commands::terminal::terminal_close,
            commands::terminal::terminal_collect_session_metadata,
            commands::terminal::terminal_create,
            commands::terminal::terminal_flow_reset,
            commands::terminal::terminal_get_bracketed_paste,
            commands::terminal::terminal_probe_claude,
            commands::terminal::terminal_agent_panes,
            commands::terminal::terminal_get_grid,
            commands::terminal::terminal_get_saved_scrollback,
            commands::terminal::terminal_get_scrollback,
            commands::terminal::terminal_grid_diff,
            commands::terminal::terminal_grid_search,
            commands::terminal::terminal_grid_text,
            commands::terminal::terminal_list,
            commands::terminal::terminal_holder_states,
            commands::terminal::terminal_migrate_session_account,
            commands::terminal::terminal_report_tree_reset,
            commands::terminal::terminal_report_bridge_registration_failure,
            commands::terminal::terminal_resize,
            commands::terminal::terminal_save_scrollback,
            commands::terminal::terminal_session_clear_restore_pending,
            commands::terminal::terminal_claude_session_list_live,
            commands::terminal::terminal_session_list_history,
            commands::terminal::session_ledger_report,
            commands::terminal::session_ledger_capture,
            commands::terminal::terminal_session_list_open,
            commands::terminal::terminal_holder_sweep_settled,
            commands::terminal::terminal_holder_sweep_status,
            commands::terminal::terminal_session_mark_restore_pending,
            commands::terminal::terminal_session_note_created_pane,
            commands::terminal::terminal_session_mark_awaiting_account,
            commands::terminal::claude_default_config_home,
            commands::terminal::terminal_session_record_close,
            commands::terminal::terminal_session_set_finished,
            commands::terminal::terminal_session_record_open,
            commands::terminal::terminal_session_rebind_terminal,
            commands::terminal::terminal_session_sync_zone,
            commands::terminal::terminal_set_title,
            commands::terminal::terminal_set_page,
            commands::terminal::terminal_set_visibility,
            commands::terminal::terminal_in_front,
            commands::folder_is_gone::folder_is_gone,
            commands::terminal::terminal_write,
            commands::terminal_analysis::analyze_architecture,
            commands::terminal_analysis::analyze_change_impact,
            commands::terminal_analysis::analyze_cross_tab,
            commands::terminal_analysis::analyze_page_architecture,
            commands::terminal_analysis::analyze_plan_progress,
            commands::terminal_analysis::analyze_session_summary,
            commands::terminal_analysis::get_latest_plan_content,
            // Pop-out terminal windows (Phase 1)
            commands::terminal_windows::assign_session_to_window,
            commands::terminal_windows::close_empty_terminal_windows,
            commands::terminal_windows::close_terminal_window,
            commands::terminal_windows::focus_runner_window,
            commands::terminal_windows::get_window_assignments,
            commands::terminal_windows::list_runner_windows,
            commands::terminal_windows::open_elevated_terminal,
            commands::terminal_windows::open_terminal_window,
            commands::test_orchestrator::delete_orchestration_plan,
            commands::test_orchestrator::execute_test_orchestration,
            commands::test_orchestrator::generate_test_from_orchestration,
            commands::test_orchestrator::get_saved_requests_for_orchestration,
            commands::test_orchestrator::list_orchestration_plans,
            commands::test_orchestrator::plan_test_orchestration,
            commands::test_orchestrator::save_orchestration_plan,
            commands::testing::analyze_page_playwright,
            commands::testing::analyze_page_playwright_script,
            commands::testing::analyze_page_vision,
            commands::testing::create_test_association,
            commands::testing::create_verification_test,
            commands::testing::delete_test_association,
            commands::testing::delete_verification_test,
            commands::testing::execute_test_by_id,
            commands::testing::execute_tests_by_ids,
            commands::testing::execute_verification_test,
            commands::testing::execute_verification_test_suite,
            commands::testing::export_all_tests_to_file,
            commands::testing::export_tests_to_file,
            commands::testing::generate_test_metadata,
            commands::testing::generate_test_with_ai,
            commands::testing::get_config_test_associations,
            commands::testing::get_task_run_test_results,
            commands::testing::get_test_results,
            commands::testing::get_test_type_info,
            commands::testing::get_verification_test,
            commands::testing::get_workflow_run_context,
            commands::testing::import_tests_from_file,
            commands::testing::list_recent_task_runs,
            commands::testing::list_verification_tests,
            commands::testing::update_verification_test,
            commands::testing::validate_test_definition,
            commands::tiered_info::cleanup_old_runs,
            commands::tiered_info::delete_ai_session,
            commands::tiered_info::get_ai_session_history,
            commands::tiered_info::get_config_statistics,
            commands::tiered_info::get_debugging_context,
            commands::tiered_info::get_debugging_context_prompt,
            commands::tiered_info::get_execution_options,
            commands::tiered_info::get_failed_runs,
            commands::tiered_info::get_flakiness_summary,
            commands::tiered_info::get_flaky_templates,
            commands::tiered_info::get_flaky_transitions,
            commands::tiered_info::get_recent_runs,
            commands::tiered_info::get_run_details,
            commands::tiered_info::record_run,
            commands::token_analytics::get_cost_by_model,
            commands::token_analytics::get_cost_by_phase,
            commands::token_analytics::get_cost_by_target_app,
            commands::token_analytics::get_daily_cost,
            commands::token_analytics::get_provider_latency,
            commands::token_analytics::get_task_run_costs,
            commands::token_analytics::get_token_usage_summary,
            commands::transcript::generate_workflow_standalone,
            commands::transcript::transcript_find_external_processes,
            commands::transcript::transcript_get_latest,
            commands::transcript::transcript_list_sessions,
            commands::transcript::transcript_read_session,
            commands::transcript::transcript_read_user_prompts,
            commands::transcript::transcript_session_digests,
            commands::ui_bridge::ui_bridge_discover,
            commands::ui_bridge::ui_bridge_discover_states_from_fingerprints,
            commands::ui_bridge::ui_bridge_discover_states_native,
            commands::ui_bridge::ui_bridge_execute_action,
            commands::ui_bridge::ui_bridge_execute_component_action,
            commands::ui_bridge::ui_bridge_get_component,
            commands::ui_bridge::ui_bridge_get_components,
            commands::ui_bridge::ui_bridge_get_element,
            commands::ui_bridge::ui_bridge_get_elements,
            commands::ui_bridge::ui_bridge_get_snapshot,
            commands::ui_bridge::ui_bridge_reload_webview,
            commands::ui_bridge::ui_bridge_run_exploration,
            commands::ui_bridge::ui_bridge_run_exploration_native,
            commands::ui_bridge::ui_bridge_stop_exploration,
            commands::ui_bridge::ui_bridge_stop_exploration_native,
            commands::ui_bridge_baselines::sm_delete_baseline,
            commands::ui_bridge_baselines::sm_get_baseline,
            commands::ui_bridge_baselines::sm_list_baselines,
            commands::ui_bridge_baselines::sm_save_baseline,
            ui_error::clear_ui_error,
            ui_error::get_ui_error,
            ui_error::report_ui_error,
            commands::video::get_video_recording_status,
            commands::video::start_video_recording,
            commands::video::stop_video_recording,
            commands::watchers::create_watcher,
            commands::watchers::delete_watcher,
            commands::watchers::get_watcher,
            commands::watchers::list_watchers,
            commands::watchers::set_watcher_enabled,
            commands::watchers::update_watcher,
            commands::web_integration::get_settings_health,
            commands::web_integration::get_web_integration_status,
            commands::web_integration::get_web_frontend_origin,
            commands::web_integration::redeem_pair_code,
            commands::web_integration::save_web_integration_settings,
            commands::web_integration::test_web_integration_connection,
            commands::window_manager::activate_system_window,
            commands::window_manager::list_system_windows,
            commands::workflow_events::emit_workflow_event,
            commands::worktrees::merge_worktree,
            commands::worktrees::merge_worktree_force
            ]);
            move |invoke: tauri::ipc::Invoke<tauri::Wry>| -> bool {
                tauri_command_audit::record(invoke.message.command());
                // This closure is called on the window thread, and every
                // command runs on a command thread: a command run here holds
                // the window for as long as it takes (`command_lane`).
                let inner = Arc::clone(&inner);
                let resolver = invoke.resolver.clone();
                qontinui_runner_lib::command_lane::global().submit(
                    invoke.message.command().to_string(),
                    // Route by name BEFORE calling: a generated handler
                    // consumes the `Invoke` even when it does not own the
                    // command, so handlers cannot be chained. Commands moved
                    // onto a module's `ipc_group!` dispatch through that
                    // group's small frame; the rest still go through the
                    // central list above until Phase 2c of plan
                    // 2026-10-02-split-run-app-invoke-handler deletes it.
                    move |command| match ipc_registry::lookup(command) {
                        Some(group) => group(invoke),
                        None => inner(invoke),
                    },
                    move |message| resolver.reject(message),
                );
                true
            }
        })
        .manage(shared_app_state)
        .manage(launch_env.clone()) // Item 3: typed startup env snapshot, read once in run_app()
        .manage(bridge_compartment)
        .manage(execution_compartment)
        .manage(integration_compartment)
        .manage(health_compartment)
        .manage(storage_compartment)
        .manage(log_api_store)
        .manage(rag_state)
        .manage(instance_manager) // For multi-instance management (dev feature)
        .manage(session_manager) // For interactive AI session commands
        .manage(terminal_manager) // For embedded PTY terminal sessions
        .manage(tokio::sync::Mutex::new(
            qontinui_runner_lib::accessibility::AccessibilityManager::default(),
        )) // Native cross-platform accessibility API
        .manage(std::sync::Arc::new(
            commands::spec_sync_state::SpecSyncStateBus::new(),
        )) // P2 SSE remediation: useSpecSync progress mirror, consumed by /ui-bridge/sdk/spec-sync/{status,stream}
        // Tauri command handlers are registered through `.invoke_handler`
        // above: modules moved onto `crate::ipc_group!` are routed by
        // `ipc_registry`, the rest by the central `generate_handler!` list
        // until plan 2026-10-02-split-run-app-invoke-handler moves them too.
        // The remaining per-module `plugin()` fns are dead — Tauri 2 plugin
        // commands are reachable only as `plugin:<name>|<cmd>` and the
        // frontend invokes bare names (rolled back at `1f1d807f6`) — and are
        // deleted as each module moves.
        .setup(|app| {
            info!("Tauri application setup starting");
            boot_stage::stamp(boot_stage::BootStage::TauriSetup);

            // Capture the primary's boot instant ONCE, synchronously, before
            // anything can serve a request. It is the reference the PID-reuse
            // guard keys on (`PaneLook::claude_present`), and it is
            // now shared by BOTH `tracking_health` consumers: the 600 s
            // periodic task and the on-demand `GET /restart-readiness` pass
            // (plan 2026-08-29-no-single-answer-…, D5). Two passes keyed on
            // different instants could disagree; a readiness verdict that
            // disagrees with /health is worse than the buried number it
            // replaces. Never `now()` at call time — see the OnceLock's docs.
            session::tracking_health::set_primary_boot_unix_millis(
                chrono::Utc::now().timestamp_millis(),
            );

            // Announce the agent-registry break-glass ONCE, loudly, if it is
            // set. A per-spawn warn in a busy log is not discoverable; an
            // operator who exported this months ago otherwise has no signal
            // that spawn authorization is off on this runner.
            agent_authorization::log_break_glass_at_startup();

            // Boot-restore remediation item 1 — classify THIS boot (crash
            // recovery vs planned restart) exactly once, synchronously,
            // BEFORE the API server / frontend restore can race it.
            // `classify_boot` reads the PRIOR shutdown marker, stashes the
            // classification in a process-wide OnceLock, and immediately
            // re-marks the marker `clean:false` for the now-running process.
            // Consumers (`resume_ai_sessions` via mcp_api.rs, the terminal
            // restore path via `terminal_session_list_open`) read the stash —
            // a command-time file read would ALWAYS see `clean:false` after
            // this point and permanently classify "crash".
            {
                let marker_path = session::shutdown_marker::marker_path();
                let boot = session::shutdown_marker::classify_boot(&marker_path);
                if boot.crash_recovery {
                    warn!(
                        teardown_complete = boot.teardown_complete,
                        "boot classification: previous shutdown was NOT clean — crash recovery"
                    );
                } else {
                    info!(
                        teardown_complete = boot.teardown_complete,
                        "boot classification: previous shutdown was clean — planned restart"
                    );
                }

                // Phase 4 (P1) crash observability — when the prior shutdown
                // was unclean, harvest the crash evidence WER already recorded
                // and drop a `.dev-logs/crash_<unix-ms>.txt` breadcrumb so this
                // abort family (notably the `0xc0000409`/BEX64 `__fastfail`
                // that bypasses every live catch) is no longer silent in
                // `.dev-logs`. No-op on a clean/first boot; fail-open, never
                // blocks boot (WER query runs on a background thread). Runs
                // BEFORE `crash_dumps::scan_on_startup` so the breadcrumb can
                // surface on `/health` this boot.
                crash_observability::harvest_boot_crash_evidence(boot);
            }

            // Plan 2026-05-18-agent-spawn-coordination Phase 3 — stash a
            // global AppHandle so background tokio tasks (e.g. claim
            // heartbeats from `agent_claims`) can emit Tauri events
            // to the webview without taking an AppHandle parameter.
            tauri_app_handle::set(app.handle().clone());
            boot_stage::stamp(boot_stage::BootStage::AppHandleSet);

            // Plan 2026-05-24-federation-verify-and-gitop.md Phase 4 —
            // initialize the process-wide observable-bridge registry.
            // Each bridge mediates a per-session pull / watch / reconcile
            // lifecycle (git-ops today; the memory category was retired
            // by 2026-07-26-claude-session-memory-cutover-to-coord Phase
            // 3a). Init failure is non-fatal — the spawn sites iterate
            // the registry and an empty registry short-circuits all
            // federation.
            {
                let mut bridges: Vec<
                    std::sync::Arc<dyn qontinui_runner_lib::observable_bridge::RunnerObservableBridge>,
                > = Vec::new();
                // GitOpBridge — the `git_op` observable category.
                // Registered unconditionally (default ON). Init failure
                // is non-fatal.
                match qontinui_runner_lib::observable_bridge::git_ops::GitOpBridge::new() {
                    Ok(bridge) => {
                        let arc = std::sync::Arc::new(bridge);
                        // Keep the concrete Arc as Tauri State for
                        // runner-shutdown `shutdown_all` (hook teardown),
                        // and register it as a trait object for dispatch.
                        app.manage(arc.clone());
                        bridges.push(arc);
                        info!("git-op federation bridge initialized");
                    }
                    Err(e) => {
                        warn!(
                            "git-op federation bridge init failed ({}); git federation disabled this session",
                            e
                        );
                    }
                }
                // Install the `git_op` kill-switch resolver BEFORE publishing
                // the registry, so a bridge is never reachable without the
                // switch that governs it. (Both calls sit in the same
                // synchronous `.setup` closure, so no spawn can interleave
                // today — this ordering just refuses to depend on that.)
                //
                // The bridge lives in the lib crate and `settings` lives here
                // in the bin, so the lib cannot read the setting itself; it
                // calls back through this closure instead.
                //
                // Registration happens once; the RESOLUTION happens per
                // session, because this closure re-reads settings on every
                // call. That is what keeps the flag flippable without a
                // runner restart — this fleet never restarts runners, so a
                // value cached here would make the switch inoperable.
                //
                // Plan: `2026-07-28-git-op-federation-lost-its-kill-switch`.
                qontinui_runner_lib::observable_bridge::init_git_op_enabled_provider(Box::new(
                    || settings::load_settings().ai.git_op_federation_enabled,
                ));
                qontinui_runner_lib::observable_bridge::init_registry(bridges);
            }

            // Plan 2026-05-22-coord-native-session-coordination Phase 2 —
            // unified Session primitive. Materialize the registry here
            // because the PTY / Claude-CLI transports need an `AppHandle`
            // (only available inside .setup). The registry is .manage()'d
            // so `commands::session::*` can pull it via `tauri::State`.
            //
            // The terminal manager is fetched via `app.state::<>()` so we
            // don't need a `move` closure on `.setup()` (other captures in
            // the existing setup body rely on non-`move` semantics; see
            // the comment block above this closure).
            {
                // Ensure the per-device identity file exists before any
                // consumer reads it (the session machinery below, the coord
                // data-plane bearer, and the sign-in device-binding step).
                // On a fresh production install there is no machine.json and
                // no end user runs `qontinui_profile device init`, so mint the
                // identity here on first launch; on an existing file this just
                // backfills the canonical `device_id` key. Fail-open + no-op
                // when already canonical.
                qontinui_runner_lib::pair::ensure_device_initialized();

                // One binding store (plan 2026-09-20 D4). Four
                // `paired_user.json` copies were found on the operator box,
                // and which one a process reads decides which tenants it
                // believes exist. Merge the copies under a path THIS process
                // would itself compute — the bare `data_local_dir()` default
                // and a set `$QONTINUI_SECURE_STORAGE_DIR`, nothing found by
                // scanning — into the canonical one. Absorbed copies are only
                // read; converge never renames, rewrites or deletes one.
                // Best-effort and fail-open: with no env override the
                // candidate set is one path and this is a no-op.
                if qontinui_runner_lib::pair::converge_binding_store().wrote_canonical {
                    commands::web_integration::notify_tenant_bindings_changed();
                }
                // After convergence, heal a canonical `paired_user.json` that
                // is absent or blank while valid credentials coord still binds
                // exist (plan 2026-09-29-vanished-paired-user-json-…, Phase 1).
                // OFF the setup thread, fire-and-forget: a heal that has work
                // to do opens the credential store and may write the legacy
                // slot, and a keychain call can block up to its timeout —
                // which on this thread stalls window creation. It logs its own
                // outcome, and the refresher repeats it every tick, so a
                // thread that fails to spawn loses nothing but latency.
                if let Err(e) = std::thread::Builder::new()
                    .name("paired-user-heal".into())
                    .spawn(|| {
                        if qontinui_runner_lib::pair::heal_vanished_paired_user().wrote() {
                            commands::web_integration::notify_tenant_bindings_changed();
                        }
                    })
                {
                    tracing::debug!(
                        "startup paired_user.json heal thread did not spawn ({e}); the \
                         refresher's next tick runs it"
                    );
                }

                let app_handle = app.handle().clone();
                let term_state: tauri::State<'_, std::sync::Arc<terminal::TerminalManager>> =
                    app.state();
                let term_for_session = term_state.inner().clone();
                // Instance-scope the outbox dir so every spawn-test / named
                // secondary runner gets its OWN `instance-<name>/` outbox file
                // instead of racing the primary on a single shared
                // `session-outbox.jsonl`. `scope_path` is a no-op for the
                // primary (no `QONTINUI_INSTANCE_NAME`), so the primary keeps
                // resolving to the legacy unscoped path — its pending outbox
                // rows are never orphaned. `OutboxWriter::open` create_dir_all's
                // the parent, so the scoped dir is created automatically.
                let outbox_dir =
                    instance::scope_path(&qontinui_runner_lib::ambient::runner_dir_or_cwd());
                let outbox_path = outbox_dir.join("session-outbox.jsonl");
                tracing::info!(
                    path = %outbox_path.display(),
                    instance = ?instance::instance_name(),
                    "session: resolved outbox path"
                );
                let outbox = match session::local_store::OutboxWriter::open(&outbox_path) {
                    Ok(o) => std::sync::Arc::new(o),
                    Err(e) => {
                        // Fall back to a tempdir outbox so the registry
                        // still works in dev / first-launch scenarios
                        // where ~/.qontinui isn't writable.
                        tracing::warn!(
                            error = %e,
                            path = %outbox_path.display(),
                            "session: outbox open failed — using ephemeral fallback"
                        );
                        let fallback = std::env::temp_dir()
                            .join("qontinui-runner-session-outbox.jsonl");
                        std::sync::Arc::new(
                            session::local_store::OutboxWriter::open(&fallback)
                                .expect("session: ephemeral outbox open failed"),
                        )
                    }
                };
                // Session-automation Phase 0 — keep an outbox handle for the
                // AI-session coord registrar so it writes to the SAME outbox the
                // CoordSync drain loop drains (registration reuses the existing
                // drain → auth → retry → 409-idempotency machinery).
                let registrar_outbox = outbox.clone();
                let coord_sync_facade = session::coord_sync::CoordSync::new(outbox);
                let pty_transport: session::DynTransport =
                    std::sync::Arc::new(session::transport::pty::PtyTransport::new(
                        term_for_session.clone(),
                        app_handle.clone(),
                    ));
                let claude_cli_transport: session::DynTransport = std::sync::Arc::new(
                    session::transport::claude_cli::ClaudeCliTransport::new(
                        term_for_session.clone(),
                        app_handle.clone(),
                    ),
                );
                let workflow_transport: session::DynTransport = std::sync::Arc::new(
                    session::transport::workflow::WorkflowTransport::new(),
                );
                let machine_id = qontinui_runner_lib::ambient::read_machine_json()
                    .device_uuid()
                    .unwrap_or_else(uuid::Uuid::new_v4);
                // Helper Task Queue (plan 2026-06-29, Phase 1.3) — the
                // helper-task registrar shares the SAME outbox (and thus the
                // same CoordSync drain) as the AI-session registrar. Managed
                // as Tauri state so the spec-check yellow-band hook
                // (`helper_tasks::maybe_emit_spot_check`) can reach it.
                // Restore the persisted store (collected answers + task
                // provenance + emit cooldowns) BEFORE anything can emit or
                // render — a restart must not discard human verdicts (coord
                // only serves answers newer than the poll cursor).
                helper_tasks::load_persisted_store();
                let helper_task_registrar =
                    helper_tasks::HelperTaskRegistrar::new(registrar_outbox.clone(), machine_id);
                app.manage(helper_task_registrar);
                // Closeout spool (plan
                // 2026-08-28-closeout-has-no-durable-store-when-the-runner-is-offline,
                // Phase 3) — the loopback coord-write forwarders in `mcp_api`
                // record an UNREACHABLE register-gate / coord_post_finding here
                // instead of losing it, and the `CoordSync` drain above replays
                // it under the credential this runner already holds.
                //
                // Same `registrar_outbox` Arc as every other producer, for the
                // same reason: two `OutboxWriter`s over one file each keep their
                // own seq counters and append cursor, so a second one would mint
                // colliding seqs and interleave compaction rewrites. Installed
                // as a process global rather than on `ApiState` because the
                // forwarder that needs it takes no axum `State` at all; see the
                // module doc.
                if !session::closeout_spool::install(registrar_outbox.clone(), machine_id) {
                    tracing::warn!(
                        "session: closeout spool was already installed — keeping the first \
                         handle (a second OutboxWriter over one file would collide)"
                    );
                }
                // Gate-continuation outcome outbox (plan
                // 2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume,
                // Phase 2) — `agent_runtime::post_continuation_outcome` writes a
                // consume outcome here before its direct post, and the
                // `CoordSync` drain retries whatever coord did not confirm. Same
                // `registrar_outbox` Arc as the closeout spool, for the same
                // collision reason. `agent_runtime::spawn_runtime` starts long
                // before this point; an outcome posted in that window is held
                // in the module's bounded pre-install buffer and written to the
                // outbox by this install, not lost.
                if !session::continuation_outcome_outbox::install(
                    registrar_outbox.clone(),
                    machine_id,
                ) {
                    tracing::warn!(
                        "session: continuation-outcome outbox was already installed — keeping \
                         the first handle (a second OutboxWriter over one file would collide)"
                    );
                }
                // Transport-rung recorder (plan
                // 2026-09-07-no-per-session-record-of-which-transport-rung-
                // carried-a-coord-read, Phase 1) — the `/coord-mcp` proxy
                // records ONE `coord-transport-rung` session event per proxied
                // coord call here, so
                // success_metric/coord-mcp-first-rung-reachability has a
                // population instead of `baseline: null`. Same
                // `registrar_outbox` Arc, for the same collision reason as the
                // closeout spool above, and a process global for the same
                // reason: one install site keeps the "same Arc" invariant
                // checkable in one place.
                if !session::coord_transport_rung::install(registrar_outbox.clone(), machine_id) {
                    tracing::warn!(
                        "session: transport-rung emitter was already installed — keeping the \
                         first handle (a second OutboxWriter over one file would collide)"
                    );
                }
                // Session-automation Phase 0 (R1–R6) — register authenticated
                // AI sessions into coord.sessions with their task_run_id, so
                // they are visible + addressable + correctly stale to coord.
                // Managed as Tauri state so the interactive AI-session commands
                // (create/resume/send_user_message/close) can reach it.
                let ai_coord_registrar = std::sync::Arc::new(
                    claude_session::coord_register::AiCoordRegistrar::new(
                        registrar_outbox.clone(),
                        machine_id,
                    ),
                );
                app.manage(ai_coord_registrar.clone());
                // Phase 3 — wire the coord-sync drain + heartbeat loops.
                // `attach_app_handle` enables the conflict-event emit;
                // `attach_registry` gives the heartbeat loop a way to
                // enumerate active sessions for the stale sweep.
                coord_sync_facade.attach_app_handle(app_handle.clone());
                let registry = session::SessionRegistry::new(
                    machine_id,
                    session::SessionTransports {
                        pty: pty_transport,
                        claude_cli: claude_cli_transport,
                        workflow: workflow_transport,
                    },
                    coord_sync_facade.clone(),
                );
                coord_sync_facade.attach_registry(&registry);

                // Outbox handle kept for the restore-record mirror emitter
                // attached to the lifecycle store below (plan 2026-07-09
                // §3.4, Phase 4).
                let restore_record_outbox = registrar_outbox.clone();
                // ... and for the session RUN emitter (plan
                // 2026-10-23-session-duration-by-work-type-and-per-device-
                // session-load, Phase 4), attached to the same store below.
                let run_record_outbox = registrar_outbox.clone();

                // Transcript coord sync (plan 2026-07-09-runner-session-
                // history-cloud-sync, Phase 2) — durable mirror of AI
                // transcript blocks into the SAME session outbox the drain
                // loop reads. Gated on Settings.coord_sync_enabled (default
                // on since plan 2026-09-22-transcript-sync-default-on-with-
                // tenant-and-user-controls) inside `emit`; the AI-output
                // persist sites reach it via Tauri state.
                let transcript_emitter =
                    std::sync::Arc::new(session::transcript_emitter::TranscriptEmitter::new(
                        registrar_outbox,
                        machine_id,
                        ai_coord_registrar.clone(),
                    ));
                app.manage(transcript_emitter.clone());

                // Session repository Phase 2 (plan 2026-08-26-claude-code-
                // session-repository-in-qontinui-web) — the INTERACTIVE half
                // of the same lane. The emitter above has only ever been fed
                // by the runner's own agentic/workflow runs; this tailer feeds
                // it the operator's Claude Code tabs, keyed on the
                // `claude_code_session_id` the resume-sniffer already
                // registered with coord. Handed to the transcript watcher
                // below (which owns the file cursors) rather than owning a
                // watcher of its own.
                //
                // Managed as Tauri state so a diagnostic surface can read
                // `coverage()`; the periodic summary it starts here is what
                // makes "the tailer is running" distinguishable from "the
                // tailer is running and reaching every pane" — a Phase 2 exit
                // criterion, not an assumption.
                let session_transcript_tailer = std::sync::Arc::new(
                    session::session_transcript_tailer::SessionTranscriptTailer::new(
                        transcript_emitter,
                        ai_coord_registrar.clone(),
                    ),
                );
                session_transcript_tailer.start_coverage_reporter();
                // Token usage per session x model (plan
                // `2026-10-09-kpi-telemetry-and-dashboards` Phase 1): a
                // periodic `usage_totals` flush, plus a final one queued from
                // the registrar's close path ahead of the `Closed` row.
                session_transcript_tailer.start_usage_flusher();
                session_transcript_tailer.attach_usage_close_hook();
                app.manage(session_transcript_tailer);

                // R2 (session-lifecycle-cleanup) — pane → coord-session-id
                // store, so a restored terminal pane RESUMES its prior coord
                // session instead of orphaning the row + minting a duplicate.
                // Co-located with the session outbox under `.qontinui/runner`.
                // Co-located with — and scoped identically to — the session
                // outbox above, so a secondary instance's pane→coord-session
                // map never collides with the primary's.
                let pane_store_path =
                    instance::scope_path(&qontinui_runner_lib::ambient::runner_dir_or_cwd())
                        .join("pane-sessions.json");
                let pane_store = std::sync::Arc::new(
                    match session::pane_store::PaneSessionStore::open(&pane_store_path) {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                path = %pane_store_path.display(),
                                "session: pane store open failed — using ephemeral fallback"
                            );
                            let fallback = std::env::temp_dir()
                                .join("qontinui-runner-pane-sessions.json");
                            session::pane_store::PaneSessionStore::open(&fallback)
                                .expect("session: ephemeral pane store open failed")
                        }
                    },
                );
                app.manage(pane_store);

                // Session Manager organization store (plan
                // 2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search,
                // Phase 2) — scoped beside the pane store. An open failure is
                // NOT papered over with an empty temp-dir store: an unmanaged
                // store answers 503 on HTTP and errors in the Tauri command,
                // which the frontend renders as Unknown.
                let session_org_path =
                    instance::scope_path(&qontinui_runner_lib::ambient::runner_dir_or_cwd())
                        .join(session::session_org_store::STORE_FILE_NAME);
                match session::session_org_store::SessionOrgStore::open(&session_org_path) {
                    Ok(store) => {
                        let emitter = app.handle().clone();
                        store.set_notifier(Box::new(move |snapshot| {
                            if let Err(e) = tauri::Emitter::emit(
                                &emitter,
                                session::session_org_store::SESSION_ORG_CHANGED_EVENT,
                                snapshot,
                            ) {
                                tracing::warn!(error = %e, "session_org: change event emit failed");
                            }
                        }));
                        app.manage(std::sync::Arc::new(store));
                    }
                    Err(e) => tracing::warn!(
                        error = %e,
                        path = %session_org_path.display(),
                        "session_org: store open failed — organization is Unknown this run"
                    ),
                }

                // Phase 1 (pop-out terminal windows) — persisted window↔session
                // ownership + the runner's own window registry. Co-located with
                // — and scoped identically to — the pane store above, same
                // atomic-write pattern. `ensure_main` records the "main" window
                // on boot.
                //
                // Scoped by INSTANCE, not by API port. Port-namespacing looks
                // equivalent but is not: temp-runner ports (9877-9899) are
                // RECYCLED across spawns, so every fresh temp runner inherited
                // the `window-assignments-<port>.json` of whatever unrelated
                // runner last held that port. A month-old file recording a
                // pop-out window bound to page "default" then made the frontend
                // hide that page from the main window (it believes a pop-out
                // owns it) — and since every PTY/record is `pageId: "default"`,
                // the Terminal tab rendered ZERO panes despite dozens of live
                // PTYs, with no console error. `reconcile_orphans` never healed
                // it: it sweeps dangling `session_owner` entries, not stale
                // *window* entries. Instance names are unique per spawn, so
                // scoping here cannot inherit a foreign runner's windows. The
                // primary (no instance name) keeps the legacy unscoped path, so
                // the operator's real pop-out layout is preserved.
                let window_assignments_path =
                    instance::scope_path(&qontinui_runner_lib::ambient::runner_dir_or_cwd())
                        .join("window-assignments.json");
                // The ephemeral fallback must stay instance-unique for the same
                // reason the real path is instance-scoped — a shared temp file
                // would re-introduce exactly the cross-instance inheritance
                // this scoping removes.
                let wa_file_name = match instance::data_subdir() {
                    Some(sub) => format!("window-assignments-{sub}.json"),
                    None => "window-assignments.json".to_string(),
                };
                let window_assignments = std::sync::Arc::new(
                    match window_assignments::WindowAssignments::open(&window_assignments_path) {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                path = %window_assignments_path.display(),
                                "window_assignments: open failed — using ephemeral fallback"
                            );
                            let fallback = std::env::temp_dir()
                                .join(format!("qontinui-runner-{wa_file_name}"));
                            window_assignments::WindowAssignments::open(&fallback)
                                .expect("window_assignments: ephemeral open failed")
                        }
                    },
                );
                window_assignments.ensure_main(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0),
                );
                // Phase 2: drop any session→window owner whose target window no
                // longer exists in the persisted set (e.g. a hand-edited or
                // partially-written file), reverting those sessions to "main"
                // so no tab is stranded on a window that will never be restored.
                let reconciled = window_assignments.reconcile_orphans();
                if !reconciled.is_empty() {
                    info!(
                        count = reconciled.len(),
                        "window_assignments: reconciled orphaned session owners → main"
                    );
                }
                // Phase 2: periodic geometry capture. The operator restarts the
                // primary by rebuild-and-kill, which never runs the clean quit
                // handler — so the only way a restored window lands at its last
                // position/size is to snapshot geometry while running. Runs off
                // the main thread; getters are Result-guarded (a busy/again
                // window just skips that tick) and `update_geometry` persists
                // only on change, so an idle window writes nothing.
                let wa_for_geo_poll = window_assignments.clone();
                let geo_poll_app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                        commands::terminal_windows::capture_open_geometry(
                            &geo_poll_app,
                            &wa_for_geo_poll,
                        );
                    }
                });
                app.manage(window_assignments);

                // Durable, backend-owned terminal-session lifecycle registry,
                // keyed by `claudeSessionId`. Source of truth for "which
                // Claude sessions exist and which grid zone each belongs to",
                // replacing the fragile frontend `localStorage` snapshot.
                // Co-located with the pane store + session outbox under
                // `.qontinui/runner` (same home-dir resolution + temp-dir
                // fallback). A background poll (spawned below) lazily flips
                // dead sessions to `closed`.
                // Scope the registry file by durable INSTANCE identity, not by
                // API port. Port-namespacing looks equivalent but is not:
                // temp-runner ports (9877-9899) are RECYCLED across unrelated
                // spawns, so a fresh runner on a reused port used to `open()`
                // the previous occupant's `terminal-sessions-<port>.json` and
                // auto-restore its foreign PTYs (observed: 164 stale Jul-13
                // records → 81 phantom open records → 27 foreign `claude
                // --resume`s). The primary (no instance name) keeps the legacy
                // unscoped path unchanged; a secondary gets its own
                // `instance-<name>/` dir. Same instance-scoping convention as
                // #788's window-assignments fix (`store_path` reuses
                // `instance::scope_path`); the five call sites that previously
                // re-derived this path are all routed through the canonical
                // `session_lifecycle_store::store_path` now.
                let lifecycle_store_path =
                    session::session_lifecycle_store::store_path();
                // The ephemeral temp-dir fallback must stay instance-unique for
                // the same reason the real path is instance-scoped — a shared
                // temp file would re-introduce exactly the cross-instance
                // inheritance this scoping removes (mirrors `wa_file_name`).
                let lifecycle_fallback_name = match instance::data_subdir() {
                    Some(sub) => format!("terminal-sessions-{sub}.json"),
                    None => "terminal-sessions.json".to_string(),
                };
                let lifecycle_store = std::sync::Arc::new(
                    match session::session_lifecycle_store::SessionLifecycleStore::open(
                        &lifecycle_store_path,
                    ) {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                path = %lifecycle_store_path.display(),
                                "session: lifecycle store open failed — using ephemeral fallback"
                            );
                            let fallback = std::env::temp_dir().join(format!(
                                "qontinui-runner-{lifecycle_fallback_name}"
                            ));
                            session::session_lifecycle_store::SessionLifecycleStore::open(&fallback)
                                .expect("session: ephemeral lifecycle store open failed")
                        }
                    },
                );
                // Session-identity fabric Phase 1 — let the AI-session
                // registrar persist the coord-minted `fsh_` session handle
                // next to `claude_session_id` in this durable store, so a
                // restart re-presents the SAME handle on restore-rebind.
                ai_coord_registrar.attach_lifecycle_store(lifecycle_store.clone());
                // Fabric Phase 3 (review W2) — when a terminal-session record
                // flips closed (operator close, poll-dead, no-terminal — NOT an
                // account migration, which re-keys the row onto the new PTY
                // and never closes it), close the matching coord session row so
                // sniffed registrations don't accrue as never-closing
                // coord.sessions rows. Weak, not Arc: the registrar already
                // holds this store for the handle hook, and a strong closure
                // capture would create a permanent Arc cycle. A csid the
                // registrar never registered no-ops inside close_session.
                //
                // The same observer FINALIZES the session's POLICY_COMPLIANCE
                // verdict (plan
                // `2026-07-30-session-compliance-report-enforcement.md` §A1):
                // detection keys on TURN end (exact, already wired through the
                // Stop hook), and this single-fire close is the one moment the
                // runner can say the verdict is settled rather than a
                // mid-session snapshot. Coord's store is last-write-wins per
                // session, so a close-time re-emit simply overwrites with the
                // best-informed verdict. Weak store handle for the same
                // reason as above — the store owns this closure.
                //
                // And it is the third `work_unreported` producer (plan
                // `2026-10-03-a-runner-crash-leaves-its-continuations-spawned-forever-…`
                // D2): a gate continuation orphaned by a PRIOR process
                // generation (a runner crash) whose record now closes
                // non-restorably has no in-process producer left, so report it
                // here. `record_close` may run off-runtime, hence the runtime
                // handle captured now.
                {
                    let reg = std::sync::Arc::downgrade(&ai_coord_registrar);
                    let store = std::sync::Arc::downgrade(&lifecycle_store);
                    // Tauri's global runtime handle, not `try_current()`:
                    // setup runs on the tao main thread, which has no tokio
                    // context, and the close itself may run on a bare thread.
                    let rt_handle = tauri::async_runtime::handle().inner().clone();
                    lifecycle_store.attach_close_observer(move |csid| {
                        if let Some(r) = reg.upgrade() {
                            r.close_session(csid);
                        }
                        mcp::session_compliance::finalize_on_close(csid, &store);
                        let report =
                            session::session_lifecycle_store::runner_restart_report_on_close(
                                &store,
                                csid,
                                session::tracking_health::primary_boot_unix_millis_or_init(),
                            );
                        if let Some(report) = report {
                            tracing::info!(
                                claude_session = %csid,
                                gate_id = %report.gate_id,
                                detail = %report.detail,
                                "continuation lost to a runner restart — posting work_unreported"
                            );
                            rt_handle.spawn(agent_runtime::post_runner_restart_unreported(
                                report.gate_id,
                                report.consuming_device_id,
                                report.detail,
                                report.dispatched_at,
                            ));
                        }
                    });
                }
                // Session FINISHED marker → coord (plan
                // `2026-09-01-session-finished-marker-and-unfinished-resume`
                // §5.2). `set_finished` is the one funnel both the Tauri
                // command and `POST /sessions/{id}/finish` go through; its
                // observer enqueues the `Finished` outbox row (or, on an
                // unmark, a `working` progress row), and the drain's
                // ACK stamps `finish_synced` back so the boot reconcile can
                // tell a synced mark from one coord has not seen. Weak handles
                // for the same Arc-cycle reason as the close observer above.
                //
                // The registrar resolves the coord row across BOTH runner
                // planes: its own index (AI/task-run + sniffed panes), then
                // the terminal plane through the lookup injected here — a
                // terminal-hosted `claude` registers through `SessionRegistry`
                // and its coord id lives only on the terminal. That lookup
                // keys on the PINNED harness id alone. A session the provider
                // adopted after `/clear` resolves as its PREDECESSOR does
                // (`TerminalSessionRecord::adopted_from`, walked by the
                // registrar), so a `/clear` in the pinned session reaches the
                // terminal's row while a `/clear` in a typed `claude --resume
                // X` reaches X's own row, never the pane's. The observer's
                // verdict is RETURNED to `set_finished`, so the finish route
                // reports whether coord was told instead of dropping it. And
                // every terminal binding re-delivers a mark made before the
                // terminal had a coord row, for each record whose chain
                // resolves to that terminal's pinned id — the in-process
                // window between `record_open` and the bind only: a finished
                // session is not restored on boot, so nothing re-binds for it
                // after a restart (the terminal-plane twin of the registrar's
                // own late-registration re-enqueue).
                //
                // Lock order: the finish observer runs inside `set_finished`
                // AFTER the store's map guard is released (its `finish_forward`
                // serializer is still held) and receives the record; walking
                // its adoption chain reads the store (`get`, map lock only),
                // which is safe there. The bind observer runs outside every
                // store lock.
                {
                    let tm = std::sync::Arc::downgrade(&term_for_session);
                    ai_coord_registrar.attach_terminal_coord_lookup(move |csid| {
                        tm.upgrade()?.coord_session_id_for_pinned(csid)
                    });
                    // Plan `2026-11-12-transcript-autobind-adopts-a-previous-
                    // boot-row-that-a-live-pane-has-replaced`: a live pane's
                    // own row (tenant per its SessionRegistry scope, bind
                    // instant) for the live-pane adoption and the movers;
                    // `on_terminal_coord_bind` moves the registrar's entry for
                    // the pinned id onto a newly bound row BEFORE it delivers
                    // owed marks; the re-key seam moves a stale auto-bind
                    // entry onto the row it confirms.
                    let tm = std::sync::Arc::downgrade(&term_for_session);
                    let sreg = std::sync::Arc::downgrade(&registry);
                    ai_coord_registrar.attach_pane_row_tenant(move |row| {
                        use claude_session::pane_row_owner::{
                            tenant_from_scope, PaneRowFacts, PaneRowLookup,
                        };
                        // An unreadable plane is Unknown, never "gone".
                        let Some(binding) = tm.upgrade().and_then(|t| t.coord_row_bound_at(row))
                        else {
                            return PaneRowLookup::Unknown;
                        };
                        let Some((bound_at_ms, bind_seq)) = binding else {
                            return PaneRowLookup::Gone;
                        };
                        let Some(scope) = sreg.upgrade().map(|s| s.tenant_scope_of(row)) else {
                            return PaneRowLookup::Unknown;
                        };
                        PaneRowLookup::Live(PaneRowFacts {
                            tenant: tenant_from_scope(scope),
                            bound_at_ms: Some(bound_at_ms),
                            bind_seq: Some(bind_seq),
                        })
                    });
                    let reg = std::sync::Arc::downgrade(&ai_coord_registrar);
                    term_for_session.attach_coord_bind_observer(
                        move |pinned, terminal_id, coord_id| {
                            if let Some(r) = reg.upgrade() {
                                r.on_terminal_coord_bind(pinned, terminal_id, coord_id);
                            }
                        },
                    );
                    let reg = std::sync::Arc::downgrade(&ai_coord_registrar);
                    registry.attach_rekey_observer(move |row, csid, source| {
                        if let Some(r) = reg.upgrade() {
                            r.note_pane_row(row, csid, source);
                        }
                    });
                    let reg = std::sync::Arc::downgrade(&ai_coord_registrar);
                    let tailer_for_finish = app
                        .try_state::<std::sync::Arc<
                            session::session_transcript_tailer::SessionTranscriptTailer,
                        >>()
                        .map(|t| t.inner().clone());
                    lifecycle_store.attach_finish_observer(move |rec| {
                        use session::session_lifecycle_store::{FinishSync, LocalOnlyReason};
                        let verdict = match reg.upgrade() {
                            Some(r) => r.forward_finish_change(rec),
                            None => FinishSync::LocalOnly(LocalOnlyReason::NoForwarder),
                        };
                        // A finished continuation releases its anchor slot
                        // without exiting, so replay what was deferred against
                        // it. Detached: the store holds `finish_forward` here.
                        let (terminal_id, finished_at) = (rec.terminal_id.clone(), rec.finished_at);
                        tauri::async_runtime::spawn(async move {
                            agent_runtime::notify_continuation_holder_finished(
                                &terminal_id,
                                finished_at,
                            );
                        });
                        // Unfinished-resume phase 2: a mark for a session no
                        // runner plane has a coord row for used to stay
                        // local-only forever. Bind it through phase 1's binder
                        // now (detached); registration then delivers the owed
                        // finish itself — no second write path.
                        if rec.finished_at.is_some()
                            && matches!(
                                verdict,
                                FinishSync::LocalOnly(LocalOnlyReason::NoCoordSession)
                            )
                        {
                            if let Some(t) = tailer_for_finish.clone() {
                                // Un-throttled and retrying, on its own detached
                                // task: the finish is owed NOW, and the schedule
                                // must outlive any tail that ends meanwhile.
                                // `spawn_owed_finish_bind` needs a tokio context.
                                let rec = rec.clone();
                                tauri::async_runtime::spawn(async move {
                                    session::transcript_autobind::spawn_owed_finish_bind(&t, &rec);
                                });
                            }
                        }
                        verdict
                    });
                    let store = std::sync::Arc::downgrade(&lifecycle_store);
                    coord_sync_facade.attach_finished_ack_observer_on(
                        move |csid, finished_at, coord_row| {
                            if let Some(s) = store.upgrade() {
                                // The row whose answer read `finished` is kept
                                // with the stamp, so the finish heal knows the
                                // mark's own row after a restart.
                                s.mark_finish_synced_on(csid, finished_at, Some(coord_row));
                            }
                        },
                    );
                    // A finish the drain gave up on (coord answered, its row
                    // never read `finished`) keeps the row it was SENT to on
                    // the mark, unstamped, for the boot heal sweep.
                    let store = std::sync::Arc::downgrade(&lifecycle_store);
                    coord_sync_facade.attach_finished_unconfirmed_observer(
                        move |csid, finished_at, coord_row| {
                            if let Some(s) = store.upgrade() {
                                s.note_finish_sent_row(csid, finished_at, coord_row);
                            }
                        },
                    );
                    // Once per runner start: heal marks stamped synced over a
                    // finish coord never applied (plan 2026-11-05-finish-
                    // synced-is-stamped-on-a-2xx-that-did-not-move-session-
                    // status, Phase 5). Delayed, bounded, and it only
                    // re-sends a session's own finish.
                    session::finish_heal::spawn_boot_sweep(
                        std::sync::Arc::downgrade(&lifecycle_store),
                        std::sync::Arc::downgrade(&ai_coord_registrar),
                    );
                }
                // Unfinished-resume phase 2 — bind every lifecycle-store session
                // through Phase 1's binder at boot so a finished mark always
                // finds an R4 entry. Detached: never delays setup.
                if let Some(t) = app
                    .try_state::<std::sync::Arc<
                        session::session_transcript_tailer::SessionTranscriptTailer,
                    >>()
                    .map(|t| t.inner().clone())
                {
                    let store = lifecycle_store.clone();
                    tauri::async_runtime::spawn(async move {
                        session::transcript_autobind::bind_lifecycle_sessions(&t, &store).await;
                    });
                }
                // Append-only session-snapshot HISTORY (session-restore
                // shim-fix plan, Phase 4): a durable JSONL audit of the full
                // session set, written on every layout-meaningful registry
                // change plus a periodic heartbeat (driven from the liveness
                // poll below). Lives in the runner's own app-data
                // (`~/.qontinui/runner/session-restore/`), INSTANCE-scoped like
                // the lifecycle file so temp runners never pollute the
                // primary's history. NEVER read by the restore path — it is
                // the manual/assistant fallback when auto-restore restores
                // nothing. Fail-open: an open failure just leaves the sink
                // unattached (registry keeps working, history is skipped).
                let snapshot_history_path =
                    session::session_lifecycle_store::snapshot_history_path();
                match session::snapshot_history::SnapshotHistory::open(&snapshot_history_path) {
                    Ok(history) => {
                        lifecycle_store.attach_snapshot_history(std::sync::Arc::new(history));
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            path = %snapshot_history_path.display(),
                            "session: snapshot history open failed — layout audit disabled"
                        );
                    }
                }

                // Write-time restorability stamp for the snapshot history
                // (phantom-id plan B5): every history entry records whether its
                // id had a transcript on disk AT THE MOMENT it was written. The
                // 2026-07-08 incident's recovery lines named ids that no
                // `--resume` could ever load, and nothing in the line said so —
                // by the time a human reads the history, the disk state that
                // would reveal it is long gone. Read-only + snapshot-path only:
                // the registry never consults the probe, so this can describe
                // restore behavior but not change it.
                let transcript_index =
                    std::sync::Arc::new(session::reconcile::DiskTranscriptIndex::discover());
                lifecycle_store.attach_transcript_probe(transcript_index.clone());

                // Observation epoch (plan 2026-10-28-force-exited-runner-strands-
                // open-sessions-out-of-the-restore-set): latch the PRIOR
                // process's last successful observation BEFORE the census
                // latches, so census, restore read and ledger roster share one
                // admission. The liveness poll advances it below.
                lifecycle_store.attach_observation_epoch(std::sync::Arc::new(
                    session::observation_epoch::ObservationEpoch::open(
                        &session::observation_epoch::epoch_path(),
                        session::session_ledger::process_boot_ms(),
                    ),
                ));
                // Same plan, Phase 3: the prior marker anchors open rows only
                // when it says the teardown FINISHED — also before the latch.
                lifecycle_store.attach_prior_teardown_complete(
                    session::shutdown_marker::boot_classification()
                        .is_some_and(|b| b.teardown_complete),
                );

                // RESTORE CENSUS (plan
                // `2026-08-16-runner-session-info-dropdown-and-restore-verification`
                // D6/P5) — LATCH the pre-restart `expected` set RIGHT HERE, and
                // exactly once.
                //
                // Placement is the whole correctness argument (R3): this line
                // runs after the store is opened and after `classify_boot`
                // stashed the boot classification (both above), but BEFORE the
                // boot reconcile pass, the liveness poll and the frontend's
                // restore drain — none of which can run until setup returns.
                // So the latched set is the SHUTDOWN-time set, read before any
                // restore mutates a record, never a set re-derived from what
                // came back (which would make `verdict: "match"` vacuous and
                // "wrong in the operator's favour").
                //
                // `boot_classification()` — NOT `classify_boot()`, which
                // rewrites the marker on first call; it already ran above, so
                // the stash is populated. The census owns no path of its own:
                // it reads this instance-scoped store and this instance's
                // marker, so a temp runner cannot inherit the primary's census
                // (the 2026-08-10 regression).
                session::restore_census::latch_expected(
                    &lifecycle_store,
                    transcript_index.as_ref(),
                    chrono::Utc::now().timestamp_millis(),
                    session::shutdown_marker::boot_classification(),
                );

                // Hold every restore candidate whose account cannot be
                // resolved BEFORE the liveness poll starts: restore is lazy per
                // page, so a page opened more than ~3 minutes from now would
                // otherwise find its needs-account rows already closed
                // `no-terminal`. Same boot inputs as the restore read itself.
                {
                    let boot = session::shutdown_marker::boot_classification();
                    let held = lifecycle_store.hold_unresolved_account_candidates(
                        boot.and_then(|c| c.prior_marker_at),
                        boot.map(|c| !c.crash_recovery).unwrap_or(false),
                        transcript_index.as_ref(),
                    );
                    if !held.is_empty() {
                        tracing::info!(
                            count = held.len(),
                            "session: holding restore candidates whose account is unknown until the operator chooses one"
                        );
                    }
                }

                // Phase 4 of `2026-08-22-wip-custody-rebuild-survivable-
                // attribution` — the DISK half of the same set.
                //
                // ORDER IS LOAD-BEARING: latch the PREVIOUS boot's ledger off
                // disk FIRST, then write this boot's. Reversed, this process
                // overwrites the only record of what the last one had open —
                // which is precisely the question a post-rebuild report exists
                // to answer.
                //
                // `restore_census`'s `expected` lives in a process-wide
                // `OnceLock` with zero disk persistence, so it dies with the
                // runner. This makes the same information survive the kill a
                // rebuild performs.
                let _prior_ledger = session::session_ledger::load_prior_once();
                {
                    let boot_ledger = session::session_ledger::capture(
                        &lifecycle_store,
                        transcript_index.as_ref(),
                        session::session_ledger::REASON_BOOT_LATCH,
                        chrono::Utc::now().timestamp_millis(),
                        session::shutdown_marker::boot_classification(),
                    );
                    // `persist_capture` REFUSES to overwrite a non-empty prior
                    // ledger with an empty capture: if the registry happens to
                    // read empty here (fresh instance, lost registry, store
                    // open failure), the only record of what the LAST boot had
                    // open would be destroyed, and the NEXT boot would report a
                    // fabricated `verdict: "match"` off a file we wrote.
                    session::session_ledger::persist_capture(&boot_ledger);
                }

                // Restore-registry cloud mirror (plan 2026-07-09-runner-
                // session-history-cloud-sync §3.4, Phase 4; gate split off
                // into its own toggle by plan
                // 2026-07-10-split-cloud-sync-consent) — every registry
                // write/refresh mirrors a debounced `restore-record` session
                // event into the SAME outbox the CoordSync drain reads,
                // gated on Settings.session_metadata_sync_enabled (off ⇒ no
                // outbox entry, nothing leaves the machine). The coord
                // session id for a record resolves through its hosting
                // terminal's coord mirror (`terminal_create` stores it on
                // the TerminalSession).
                {
                    let tm = term_for_session.clone();
                    let restore_record_emitter = std::sync::Arc::new(
                        session::restore_record_emitter::RestoreRecordEmitter::new(
                            restore_record_outbox,
                            machine_id,
                            Box::new(move |terminal_id: &str| {
                                tm.get(terminal_id).and_then(|s| s.coord_session_id())
                            }),
                        ),
                    );
                    lifecycle_store.attach_restore_record_emitter(restore_record_emitter);
                }

                // Session RUN ledger (plan 2026-10-23-session-duration-by-work-
                // type-and-per-device-session-load, Phase 4) — every counted
                // open→close interval of a lifecycle record becomes a durable
                // coord.session_runs row: `start` / `merge` / `end` rows ride the
                // SAME outbox to `POST /coord/session-runs`, gated on
                // Settings.session_metadata_sync_enabled like the restore mirror.
                // The agentic plane (AiCoordRegistrar) shares the emitter so a
                // session both planes see lands on one (ccsid, run_seq) row.
                {
                    let tm = term_for_session.clone();
                    let run_record_emitter = std::sync::Arc::new(
                        session::run_record_emitter::RunRecordEmitter::new(
                            run_record_outbox,
                            machine_id,
                            Box::new(move |terminal_id: &str| {
                                tm.get(terminal_id).and_then(|s| s.coord_session_id())
                            }),
                        ),
                    );
                    lifecycle_store.attach_run_record_emitter(run_record_emitter.clone());
                    ai_coord_registrar.attach_run_record_emitter(run_record_emitter.clone());
                    // Boot sweep: agentic runs the previous process left open
                    // ended when it stopped (`runner-stopped`, at their last
                    // known activity) — before any session re-registers.
                    run_record_emitter.end_previous_process_agentic_runs();
                    // The agentic plane's process-exit hook (a `ClaudeSession`
                    // waiter thread) reaches it through the global.
                    session::run_record_emitter::install_global(run_record_emitter);
                }

                let poll_lifecycle_store = lifecycle_store.clone();
                let reconcile_lifecycle_store = lifecycle_store.clone();
                let health_lifecycle_store = lifecycle_store.clone();
                // Phase 4 (§3.4) — the handoff receiver materializes a local
                // restore-registry record from a mirrored restore-record
                // event when this device accepts a handoff.
                let handoff_lifecycle_store = lifecycle_store.clone();
                // Runner-local per-session PR reconciler: attributes each live
                // session's PRs from the `Session-Id` git trailer its commits
                // carry, projecting open/merged status into
                // `project.session_prs` for the Terminal zone-header dropdown.
                // Detached for the process lifetime (like the liveness poll
                // below); best-effort at startup then every 30s.
                session_pr_reconciler::start(lifecycle_store.clone());
                let holder_sweep_store = lifecycle_store.clone();
                app.manage(lifecycle_store);
                // The egress switches' session-tenant lookups (relay frames,
                // remote attach) read the lifecycle store and the AI-session
                // registrar through this handle; both are managed by now.
                egress::install_session_tenant_lookup(app.handle().clone());

                // VT output sanitizer: terminal output is UNTRUSTED (whatever a
                // child process / remote host / `cat`'d file emits). This hook
                // runs FIRST on every PTY chunk — before the grid parser, the
                // scrollback tee, and the frontend emit — and strips OSC 52
                // (clipboard set/query, the headline security fix) and scrubs
                // control bytes out of OSC 0/1/2 (title) + OSC 8 (hyperlink)
                // payloads, while passing everything else (OSC 633 shell
                // integration, DEC ?2026 sync output, SGR/colors, bracketed
                // paste, …) through untouched. See `terminal::vt_sanitize`.
                //
                // Default-ON; set env `QONTINUI_TERMINAL_SANITIZE=0|false|off`
                // to disable (e.g. to inspect a raw stream for debugging) — in
                // that case the hook is simply not registered.
                if terminal::vt_sanitize::sanitize_enabled() {
                    term_for_session.interceptor().add_hook(Box::new(
                        terminal::vt_sanitize::VtSanitizeHook::new(),
                    ));
                }

                // PTY-holder boot sweep (plan 2026-09-12-out-of-process-pty-
                // owner-for-terminal-hosted-sessions, Phase 3): adopt every
                // pane a holder kept alive across the last runner exit, and
                // reap the dead — AFTER the sanitizer hook (an adopted pane's
                // replay is untrusted output too). It runs on its own thread
                // and never blocks setup; the webview's restore awaits its
                // "settled" signal (`terminal_holder_sweep_settled`) before
                // reading `terminal_list`. One `stat` when no pane directory
                // exists.
                terminal::holder_boot_sweep::run(
                    &term_for_session,
                    app.handle(),
                    Some(holder_sweep_store),
                );

                // (The usage-limit watcher and the fleet auto-response matcher
                // are both grid-scan pollers spawned once at startup alongside
                // the fleet fetch loop — they scan each terminal's rendered VT
                // grid rather than this raw byte stream, so they can see text
                // inside a full-screen TUI like Claude Code. See
                // `terminal::usage_limit::spawn_grid_scan_loop` and
                // `terminal::auto_response::spawn_grid_scan_loop`.)

                // Machine-wide live Claude session census (plan
                // 2026-10-01-a-commit-author-session-is-unreachable-because-every-session-roster-is-per-account,
                // Phase 2). A SIBLING of the lifecycle poll below rather than
                // part of its tick: that tick is 45s and idles without a
                // process snapshot whenever no record is open, while the census
                // must run every 60s regardless — it reports the sessions the
                // runner does NOT host. Primary-only, device-authed,
                // best-effort; see `session::census`.
                session::census::spawn_publisher(app.handle().clone());

                // Infrequent liveness poll for lazy close-detection. Every
                // 45s it snapshots open lifecycle records against the live
                // terminal manager + a single system process snapshot, runs
                // the pure `classify` decision core (asymmetric — NEVER closes
                // on uncertainty), and flips confidently-dead sessions to
                // `closed`. Detached for the process lifetime; wrapped so a
                // fallible tick never panics the loop.
                let poll_tm = term_for_session.clone();
                let poll_app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    use std::collections::HashMap as StdHashMap;
                    use std::time::Duration;

                    use session::session_lifecycle_store::{
                        boot_restore_hold, boot_restore_phase, carries_boot_restore_hold, classify,
                        match_live_terminal, PollAction, WorkerPlane,
                    };

                    // Reference instant for `PaneLook::claude_present`'s
                    // PID-reuse guard: this primary's own boot time (captured once,
                    // at task spawn — effectively boot time), NOT a per-record
                    // `opened_at`. A per-record timestamp misfires whenever a later
                    // session record reuses an already-running terminal's
                    // `terminal_id` (e.g. a reconnect into an existing pane) — the
                    // tracked PID's real creation legitimately predates that later
                    // record's `opened_at` by design, not because of PID recycling.
                    // See the doc comment on `PaneLook::claude_present`
                    // for the full incident writeup (2026-07-03).
                    let primary_boot_unix_millis = chrono::Utc::now().timestamp_millis();

                    // claudeSessionId -> consecutive claude-absent ticks,
                    // carried across ticks to debounce `NeedsConfirm`.
                    let mut consecutive_dead: StdHashMap<String, u32> = StdHashMap::new();
                    // claudeSessionId -> consecutive NO-MATCHING-TERMINAL
                    // ticks, carried across ticks to debounce the orphan
                    // close (`CloseNoTerminal`): a record matching nothing
                    // in this instance for ~4 ticks is an orphan, not
                    // uncertainty — without this it stays `open` for up to
                    // 7 days and re-qualifies for restore at every boot.
                    let mut consecutive_no_match: StdHashMap<String, u32> = StdHashMap::new();

                    // Built ONCE, outside the loop: `discover()` walks every
                    // Claude config root, and paying that on a 45s tick scales
                    // with the account roots rather than with anything that
                    // changed. The index is a directory LIST, so a session
                    // opened later is picked up by the walk it triggers, not by
                    // rebuilding this.
                    let ledger_transcript_index =
                        session::reconcile::DiskTranscriptIndex::discover();

                    loop {
                        tokio::time::sleep(Duration::from_secs(45)).await;

                        // Periodic snapshot-history heartbeat (Phase 4): the
                        // sink itself enforces the ~5-minute spacing, so
                        // calling it every tick is cheap. Runs even when the
                        // registry is empty — an empty snapshot is an honest
                        // freshness proof.
                        poll_lifecycle_store.snapshot_heartbeat();
                        // Run ledger: the agentic plane's liveness merge, on
                        // the same tick (bounded by its own 30-min cadence).
                        session::run_record_emitter::agentic_liveness_tick();

                        // Session-identity reporter (plan
                        // 2026-10-19-session-lookup-by-name-shows-claude-account-in-web,
                        // Phase 2): account root + names of every session id
                        // this box can resolve, ENDED ones included, posted to
                        // coord so a session is findable by name after it
                        // exits. Called here, BEFORE the idle `continue`
                        // below, because ended sessions need reporting on a
                        // box with no open record. Paced to its own interval,
                        // primary-only, and spawned off this tick — it never
                        // adds latency to the poll.
                        session::identity_stamp::on_lifecycle_tick();

                        // Phase 4: persist the open-session ledger ON CHANGE.
                        // The poll IS the store's periodic tick, so this is
                        // where "on change" naturally lives; the write is
                        // content-keyed, so a quiet tick costs one string
                        // comparison and no disk I/O. Fail-soft by
                        // construction — a ledger is a diagnostic and must
                        // never break the liveness poll.
                        {
                            let led = session::session_ledger::capture(
                                &poll_lifecycle_store,
                                &ledger_transcript_index,
                                session::session_ledger::REASON_POLL,
                                chrono::Utc::now().timestamp_millis(),
                                session::shutdown_marker::boot_classification(),
                            );
                            session::session_ledger::persist_capture(&led);
                        }

                        let open = poll_lifecycle_store.open_records();
                        let live = poll_tm.list();

                        // Remember what this boot has seen come back (and
                        // each row's finished / closed-by-user reading)
                        // before `prune` can delete the row a day after it
                        // closes — the since-restart report reads through
                        // this memory (plan
                        // 2026-11-20-since-restart-back-sessions-turn-missing-when-registry-rows-prune).
                        session::session_ledger::observe_tick(&poll_lifecycle_store, live.iter().cloned());

                        // Keep the SHARED always-on identity shim dir alive
                        // while any terminal is running. Materializing it is the
                        // only other liveness source, and that only fires on a
                        // NEW terminal spawn — so on a long-lived automation box
                        // (panes open, no new pane for >24h) the dir every live
                        // pane has PATH-prepended would age out and be reaped,
                        // and the next `claude` launched would resolve the real
                        // binary, lose its `--session-id` pin, and become
                        // silently unrestorable. Costs one `stat` per tick.
                        if !live.is_empty() {
                            install_effects_producer::intercept::shim_materializer::touch_identity_liveness(
                                &std::env::temp_dir(),
                            );
                        }
                        // Terminal ids live RIGHT NOW — prune() keeps every
                        // record whose terminal still lives, so retention
                        // clocks only start once the terminal itself is gone
                        // (P4: prune retention vs terminal liveness).
                        let live_terminal_ids: std::collections::HashSet<String> =
                            live.iter().map(|i| i.id.clone()).collect();

                        // Transcript-anchored reconcile steady-state guard
                        // (Phase 2 / G1). The reconcile pass disk-scans every
                        // config dir, so only run it when it can matter: when a
                        // LIVE PTY lacks a CONFIRMED record (spawn-record AND
                        // hook both missed — the capture-miss the reconcile
                        // recovers). Any live terminal that is absent from the
                        // open set, or present but unconfirmed, is not in
                        // `confirmed_terminals` below, so `needs_reconcile`
                        // fires. In the common steady state (every live PTY
                        // already confirmed) this stays false and we never
                        // disk-scan. Fail-open — a false negative just defers to
                        // the next tick / boot.
                        let confirmed_terminals: std::collections::HashSet<String> = open
                            .iter()
                            .filter(|r| r.confirmed_at.is_some())
                            .map(|r| r.terminal_id.clone())
                            .collect();
                        let needs_reconcile =
                            live.iter().any(|i| !confirmed_terminals.contains(&i.id));

                        if open.is_empty() && !needs_reconcile {
                            // Nothing to classify AND nothing to reconcile —
                            // forget any stale counters and prune, then idle
                            // WITHOUT taking the per-tick process snapshot.
                            consecutive_dead.clear();
                            consecutive_no_match.clear();
                            poll_lifecycle_store.prune(
                                chrono::Utc::now().timestamp_millis(),
                                &live_terminal_ids,
                            );
                            continue;
                        }
                        if open.is_empty() {
                            // No open records to classify, but a live PTY lacks
                            // a confirmed record (the G1 capture-miss: live PTY,
                            // empty store). Do NOT early-continue — fall through
                            // to the reconcile pass below so the miss is
                            // recovered while the PTY is still live. Still clear
                            // the stale close-detection counters (there is
                            // nothing for them to track this tick).
                            consecutive_dead.clear();
                            consecutive_no_match.clear();
                        }

                        // One system-wide look per tick, shared by every open
                        // record below: a process snapshot plus Claude Code's
                        // session registry read for every live terminal's
                        // subtree (plan 2026-11-05-npm-installed-claude-is-
                        // invisible-…), so an npm-installed `claude` (`node …
                        // cli.js`) reads present. The process table is
                        // consistent within a tick, so taking it once per record
                        // was N redundant PowerShell/`/proc` scans; `pid_alive`
                        // stays the only per-record syscall. FRESH, never the
                        // memo: this poll closes a record on an ABSENT `claude`.
                        let live_terminal_pids: Vec<u32> =
                            live.iter().filter_map(|i| i.pid).collect();
                        let crate::session::tracking_health::PollTickLook {
                            look,
                            snap_captured_at_ms,
                            tick_snapshot_ok,
                        } = crate::session::tracking_health::poll_tick_look(&live_terminal_pids)
                            .await;
                        let snap = look.snapshot();

                        // D1 identity refresh. Claude Code's per-process
                        // registry is the ONLY source for the account + name an
                        // operator actually sees, and it is deleted when the
                        // process exits — so this tick is the runner's standing
                        // chance to copy that data onto the durable record while
                        // the session is still alive. Reuses the snapshot this
                        // tick already took (the PID filter is what makes the
                        // read honest: a crashed process cannot delete its own
                        // file).
                        //
                        // Sticky by construction: a session ABSENT from this map
                        // gets no `update_identity` call at all, so a failed or
                        // partial registry read can never blank a stored account
                        // or name. An indeterminate snapshot (the fail-closed
                        // `live_pids_from_snapshot` error) degrades to "no
                        // identity data this tick", never to a blanking write.
                        let live_identity: StdHashMap<String, session::session_lifecycle_store::SessionIdentityUpdate> =
                            if open.is_empty() {
                                StdHashMap::new()
                            } else {
                                match session::claude_session_registry::live_pids_from_snapshot(snap) {
                                    // A PARTIAL read is safe here, so the rows of
                                    // every listable dir are used and an unlistable
                                    // dir only costs its own: a session missing from
                                    // this map gets no update at all (the sticky rule
                                    // above), so a hidden row can never blank a stored
                                    // account or name.
                                    Ok(live_pids) => session::claude_session_registry::read_live_sessions(
                                        &terminal::transcript::find_transcript_config_dirs(&qontinui_runner_lib::cli_profile::claude::PROFILE),
                                        &live_pids,
                                        &session::claude_session_registry::may_host_claude(snap),
                                    )
                                    .sessions
                                    .into_iter()
                                    // `read_live_sessions` returns one row per
                                    // PROCESS and several processes may report
                                    // one session id; it is sorted stably, so
                                    // keeping the FIRST row per id is a stable
                                    // choice rather than a coin flip.
                                    .fold(StdHashMap::new(), |mut acc, s| {
                                        acc.entry(s.session_id.clone())
                                            .or_insert_with(|| s.identity_update());
                                        acc
                                    }),
                                    Err(e) => {
                                        tracing::debug!(
                                            error = %e,
                                            "session lifecycle poll: live-session registry indeterminate — identity refresh skipped this tick"
                                        );
                                        StdHashMap::new()
                                    }
                                }
                            };

                        // Index the live terminals ONCE per tick (plan
                        // 2026-07-28-runner-many-sessions-performance §7a/B8).
                        // The match below used to be up to two full linear
                        // scans of `live` per open record — O(records × live)
                        // every 45s, which is exactly the shape that grows
                        // quadratically with session count. Both maps keep the
                        // FIRST live entry for a key, so the lookup result is
                        // byte-identical to the `find()` it replaces.
                        // The WORKER plane's liveness door, resolved once per
                        // tick. A record carrying `task_run_id` is a Phase-2
                        // orchestration worker with no `TerminalManager` PTY by
                        // design, so the two terminal indices below can never
                        // match it — its liveness is a `SessionManager` read.
                        // `get_state` is the same door `worker_terminal_state`
                        // reads for the Phase-3 reconciler, so the poll and the
                        // reconciler cannot disagree about whether a worker is
                        // alive. `None` here (no SessionManager in app state) is
                        // UNCERTAINTY, not death — `classify` Skips it.
                        let session_mgr = poll_app_handle
                            .try_state::<Arc<crate::claude_session::SessionManager>>();

                        // Withheld-boot-restore hold (plan
                        // `2026-10-01-drain-deferred-restore-is-swept-as-orphans`).
                        // While a coord drain withholds the boot restore, the
                        // prior boot's records match no terminal BY DESIGN —
                        // they are waiting to be restored, not orphaned — and
                        // closing them `no-terminal` strands them for good.
                        // Read once per tick: the boot instant, the restore
                        // path's own phase latch, and the drain gate (`drain_gate`,
                        // not `_for_work` — the poll defers no work).
                        let tick_boot_at_ms = session::shutdown_marker::boot_classification()
                            .map(|c| c.booted_at_ms);
                        let tick_restore_phase = boot_restore_phase();
                        // The boot-latched restorable set (plan 2026-10-28-
                        // force-exited-runner-strands-open-sessions-out-of-the-
                        // restore-set, Phase 4): its rows are held until their
                        // page's restore runs, in every phase.
                        let tick_boot_census = session::restore_census::latched();
                        let tick_drain_defers_boot_resume = !crate::coord_drain_state::drain_gate(
                            crate::coord_drain_state::SpawnOrigin::BootResume,
                        )
                        .allows();
                        let mut held_for_restore: usize = 0;
                        // The boot-census rows this tick held without judging
                        // them; carried to the next boot with the epoch.
                        let mut held_unjudged: Vec<String> = Vec::new();

                        // Review F1 (plan 2026-09-12 Phase 5): a pane a
                        // restarted runner ADOPTED from its PTY holder runs a
                        // shell and `claude` that predate this boot, so the
                        // PID-reuse guard below would call them recycled and
                        // close the record `poll-dead` — restorable, i.e. a
                        // second `claude --resume` against a live session.
                        // Its identity is proven instead by the holder's lock
                        // record (`child_start` against the live pid), and a
                        // proven pid is exempt from the boot-time comparison.
                        let holder_verified: std::collections::HashSet<u32> =
                            crate::terminal::holder_census::verified_holder_children(
                                &live
                                    .iter()
                                    .filter_map(|i| i.pid.map(|p| (i.id.clone(), p)))
                                    .collect::<Vec<_>>(),
                            );

                        let mut live_by_id: StdHashMap<&str, &_> =
                            StdHashMap::with_capacity(live.len());
                        let mut live_by_triple: StdHashMap<(&str, &str, &str), &_> =
                            StdHashMap::with_capacity(live.len());
                        for info in &live {
                            live_by_id.entry(info.id.as_str()).or_insert(info);
                            live_by_triple
                                .entry((
                                    info.page_id.as_str(),
                                    info.title.as_str(),
                                    info.working_dir.as_str(),
                                ))
                                .or_insert(info);
                        }

                        for rec in &open {
                            // D1 stickiness in action: only a session the live
                            // registry ACTUALLY reported this tick is refreshed.
                            // Absent ⇒ untouched, which is what lets the stored
                            // account/name outlive the process that produced
                            // them. `update_identity` itself writes only on a
                            // real change, so a steady-state tick costs nothing
                            // durable.
                            if let Some(update) = live_identity.get(&rec.claude_session_id) {
                                poll_lifecycle_store
                                    .update_identity(&rec.claude_session_id, update);
                            }

                            // Is this a prior-boot record whose boot restore
                            // is being withheld, or that is still waiting for
                            // its page's restore? Decided BEFORE matching: a
                            // withheld record gets the id match only (see
                            // `match_live_terminal`); a waiting one keeps the
                            // triple fallback and is only kept from the orphan
                            // close (see `BootRestoreHold`).
                            let awaiting_boot_restore =
                                tick_boot_census.is_some_and(|c| c.awaits_restore(rec));
                            let boot_hold = boot_restore_hold(
                                rec.last_seen_at,
                                tick_boot_at_ms,
                                tick_restore_phase,
                                tick_drain_defers_boot_resume,
                                awaiting_boot_restore,
                            );
                            let held = boot_hold.hold;

                            // Match the live terminal: by id first, then the
                            // (page_id, title, working_dir) triple as fallback.
                            let triple = match (rec.title.as_deref(), rec.working_dir.as_deref()) {
                                (Some(title), Some(working_dir)) => {
                                    Some((rec.page_id.as_str(), title, working_dir))
                                }
                                _ => None,
                            };
                            let info = match_live_terminal(
                                rec.terminal_id.as_str(),
                                triple,
                                &live_by_id,
                                &live_by_triple,
                                boot_hold.id_match_only,
                            );

                            // A `needs-account` row the boot restore left for
                            // the operator has no terminal BY DESIGN. Closing it
                            // `no-terminal` would drop it from the roster and
                            // from the next boot's restore set while the
                            // operator is still being asked about it, so the
                            // poll holds it (never refreshed, counters reset) until
                            // a verified resume, a close or Finish ends the wait.
                            // Only a match on the row's OWN terminal_id releases
                            // the hold; a (page_id, title, working_dir) fallback
                            // match is another tab, not this row's resume.
                            // A held row is unbound, so it never matches
                            // `Direct` through an old terminal id that now
                            // hosts another session.
                            let terminal_match =
                                session::session_lifecycle_store::PollTerminalMatch::for_record(
                                    rec,
                                    |t| live_by_id.contains_key(t),
                                    info.is_some(),
                                );
                            if session::session_lifecycle_store::poll_holds_unmatched_row(
                                &poll_lifecycle_store,
                                &rec.claude_session_id,
                                terminal_match,
                                chrono::Utc::now().timestamp_millis(),
                                &mut consecutive_dead,
                                &mut consecutive_no_match,
                            ) {
                                continue;
                            }

                            let (live_is_alive, claude_present, snapshot_ok) = match info {
                                // No matching terminal — orphan detection is
                                // independent of the process snapshot, so keep
                                // snapshot_ok=true here (unchanged behavior).
                                None => (None, false, true),
                                Some(info) => {
                                    let pid = info.pid.unwrap_or(0);
                                    let alive = crate::process_capture::health::pid_alive(pid);
                                    // Liveness = "is a live Claude present in
                                    // this PID's inclusive subtree?" — correct
                                    // for both the operator (claude is a child
                                    // of the shell) and agent (tracked PID *is*
                                    // claude, idle with zero children) shapes.
                                    // `None` is UNDECIDED (a `node`/`bun` the
                                    // session registry could not settle may be
                                    // the `claude`): this record's snapshot is
                                    // then not ok, so classify Skips it and it
                                    // is never closed on that tick.
                                    let (claude_present, snapshot_ok) =
                                        crate::session::tracking_health::poll_claude_presence(
                                            &look,
                                            pid,
                                            crate::session::tracking_health::pid_reuse_reference(
                                                pid,
                                                &holder_verified,
                                                primary_boot_unix_millis,
                                            ),
                                            tick_snapshot_ok,
                                        );
                                    (Some(alive), claude_present, snapshot_ok)
                                }
                            };

                            let prior = consecutive_dead
                                .get(&rec.claude_session_id)
                                .copied()
                                .unwrap_or(0);
                            let prior_no_match = consecutive_no_match
                                .get(&rec.claude_session_id)
                                .copied()
                                .unwrap_or(0);
                            // Restore-pending records (a boot-restore typed
                            // `claude --resume` whose handshake isn't verified
                            // yet — or whose restore FAILED and awaits a retry)
                            // must never flip `poll-dead` / `no-terminal`:
                            // classify Skips them (and accumulates no ticks)
                            // unless the session is confidently alive. A mid-
                            // restore record keeps its OLD terminal_id until
                            // the re-assert, so it naturally matches nothing.
                            let restore_pending = rec.restore_pending_at.is_some();
                            // Never-confirmed records are PROVISIONAL by
                            // design (every PTY gets one at spawn so restore
                            // has a pre-minted identity). A bare shell that
                            // never ran a provider must not be closed
                            // `poll-dead` — classify rewrites that to the
                            // non-restorable `never-started` close.
                            let confirmed = rec.confirmed_at.is_some();
                            // Which plane's evidence governs this record. A
                            // worker (`task_run_id`) is judged by the
                            // SessionManager, never by the live-terminal index
                            // it can never appear in — without this, every
                            // Phase-2 worker had its coord session row closed
                            // `"no-terminal"` ~3 ticks after dispatch while it
                            // was still running.
                            let worker_plane = match rec.task_run_id.as_deref() {
                                None => WorkerPlane::NotWorker,
                                Some(trid) => match &session_mgr {
                                    None => WorkerPlane::Unknown,
                                    // Reuse the reconciler's OWN mapping
                                    // (`signal_from_state`) rather than a
                                    // second one: a registered-but-terminal
                                    // session (`Closing` / `Closed`) is
                                    // `Errored` there, i.e. not alive — and if
                                    // this poll called it `Registered` the
                                    // record would never be retired, since
                                    // nothing else closes a worker row.
                                    Some(mgr) => match mgr.get_state(trid) {
                                        None => WorkerPlane::Gone,
                                        Some(state) => {
                                            use crate::orchestration_loop::ai_session_executor::{
                                                signal_from_state, WorkerSignal,
                                            };
                                            match signal_from_state(state) {
                                                WorkerSignal::Working
                                                | WorkerSignal::ReadyIdle => {
                                                    WorkerPlane::Registered
                                                }
                                                WorkerSignal::Errored
                                                | WorkerSignal::Gone => WorkerPlane::Gone,
                                            }
                                        }
                                    },
                                },
                            };
                            // A PTY holder is alive for this record's terminal
                            // and its adoption is still pending or retrying
                            // (plan 2026-09-12 Phase 3): held like a withheld
                            // restore — never closed `no-terminal` meanwhile.
                            let adoption_pending =
                                terminal::holder_boot_sweep::adoption_pending(&rec.terminal_id);
                            // A respawn (account migration, resume door,
                            // respawn receiver) is proving this session's new
                            // pane alive or rolling it back: its row may sit
                            // on a pane whose child already exited, and a
                            // close here would destroy what the retry or the
                            // rollback rebinds (plan
                            // 2026-10-20-account-migration-respawn-dies-during-cli-reinstall-churn).
                            let action = session::in_flight::hold_poll_action(
                                classify(
                                    live_is_alive,
                                    claude_present,
                                    prior,
                                    prior_no_match,
                                    snapshot_ok,
                                    restore_pending,
                                    confirmed,
                                    worker_plane,
                                ),
                                held || adoption_pending,
                                &rec.claude_session_id,
                            );
                            if adoption_pending && action == PollAction::Skip {
                                consecutive_no_match.remove(&rec.claude_session_id);
                            }
                            if held && action == PollAction::Skip {
                                held_for_restore += 1;
                                if carries_boot_restore_hold(
                                    rec,
                                    tick_boot_at_ms,
                                    awaiting_boot_restore,
                                    snap_captured_at_ms,
                                ) {
                                    held_unjudged.push(rec.claude_session_id.clone());
                                }
                                // A held record is waiting, not missing: any
                                // no-match streak it built before the hold is
                                // void, so the orphan debounce restarts from
                                // zero once the restore has run.
                                consecutive_no_match.remove(&rec.claude_session_id);
                            }

                            match action {
                                PollAction::KeepAlive => {
                                    // Confidently alive — self-heal a stale
                                    // restore-pending marker (the frontend's
                                    // verified-handshake clear may have been
                                    // lost with a crash).
                                    if restore_pending {
                                        poll_lifecycle_store
                                            .clear_restore_pending(&rec.claude_session_id);
                                    }
                                    // Touches `last_seen_at`; only a match on
                                    // the record's OWN terminal id also marks
                                    // it bound by this process, which a
                                    // dead-pane eviction respects — a
                                    // `(page_id, title, working_dir)` fallback
                                    // match is another tab sharing its triple.
                                    poll_lifecycle_store.note_poll_keep_alive(
                                        &rec.claude_session_id,
                                        terminal_match,
                                    );
                                    // The one liveness writer for the
                                    // `launch-failed` close rule (D3
                                    // condition 3): in memory, beside the
                                    // evidence it negates.
                                    terminal::launch_failure::registry().note_alive(
                                        &rec.claude_session_id,
                                        chrono::Utc::now().timestamp_millis(),
                                    );
                                    consecutive_dead.remove(&rec.claude_session_id);
                                    consecutive_no_match.remove(&rec.claude_session_id);
                                }
                                PollAction::NeedsConfirm => {
                                    consecutive_dead
                                        .insert(rec.claude_session_id.clone(), prior + 1);
                                    // A terminal matched this tick — any
                                    // no-match streak is broken.
                                    consecutive_no_match.remove(&rec.claude_session_id);
                                    tracing::debug!(
                                        claude_session = %rec.claude_session_id,
                                        "session lifecycle poll: no claude in subtree — confirming before close"
                                    );
                                }
                                PollAction::Close => {
                                    // `terminal-only-idle` for a tile already
                                    // restored honestly empty, `launch-failed`
                                    // for a pane whose Claude CLI never launched
                                    // (plan 2026-11-10-migration-holds-for-
                                    // missing-claude-cli, D3), else `poll-dead`.
                                    // See `close_dead_row`.
                                    terminal::launch_failure::close_dead_row(
                                        &poll_lifecycle_store,
                                        terminal::launch_failure::registry(),
                                        rec,
                                        &live_by_id,
                                        chrono::Utc::now().timestamp_millis(),
                                    );
                                    consecutive_dead.remove(&rec.claude_session_id);
                                    consecutive_no_match.remove(&rec.claude_session_id);
                                }
                                PollAction::CloseNeverStarted => {
                                    // Provisional record, provider never
                                    // started (bare shell). Nothing died —
                                    // retire it non-restorably rather than
                                    // reporting a phantom `poll-dead`.
                                    poll_lifecycle_store
                                        .record_close(
                                            &rec.claude_session_id,
                                            crate::session::session_lifecycle_store::CLOSE_REASON_NEVER_STARTED,
                                        );
                                    consecutive_dead.remove(&rec.claude_session_id);
                                    consecutive_no_match.remove(&rec.claude_session_id);
                                    tracing::info!(
                                        claude_session = %rec.claude_session_id,
                                        terminal = %rec.terminal_id,
                                        "session lifecycle poll: retiring never-confirmed provisional record (no provider ever started)"
                                    );
                                }
                                PollAction::NoMatchWait => {
                                    consecutive_no_match
                                        .insert(rec.claude_session_id.clone(), prior_no_match + 1);
                                    // A no-match tick breaks any zero-
                                    // descendant streak (the streaks are
                                    // mutually exclusive — a stale dead
                                    // counter must not survive terminal
                                    // churn and trigger an early poll-dead
                                    // close when the terminal re-matches).
                                    consecutive_dead.remove(&rec.claude_session_id);
                                    tracing::debug!(
                                        claude_session = %rec.claude_session_id,
                                        terminal = %rec.terminal_id,
                                        ticks = prior_no_match + 1,
                                        "session lifecycle poll: no matching terminal — debouncing before orphan close"
                                    );
                                }
                                PollAction::CloseNoTerminal => {
                                    // No matching terminal for several
                                    // consecutive ticks — an orphan row (e.g.
                                    // a ghost inherited from a prior process).
                                    // `"no-terminal"` is non-restorable.
                                    poll_lifecycle_store
                                        .record_close(
                                            &rec.claude_session_id,
                                            crate::session::session_lifecycle_store::CLOSE_REASON_NO_TERMINAL,
                                        );
                                    consecutive_dead.remove(&rec.claude_session_id);
                                    consecutive_no_match.remove(&rec.claude_session_id);
                                    tracing::info!(
                                        claude_session = %rec.claude_session_id,
                                        terminal = %rec.terminal_id,
                                        "session lifecycle poll: closing orphan session (no matching terminal)"
                                    );
                                }
                                PollAction::Skip => {
                                    // Uncertain — do NOT touch the counters.
                                }
                            }
                        }

                        // The classify loop has run to completion, so every
                        // live row this snapshot saw has been touched: only
                        // NOW may the observation epoch advance (never on a
                        // failed snapshot — it observed nothing). The rows the
                        // boot-census hold kept unjudged ride along, so the
                        // next boot does not read this epoch as evidence
                        // against them.
                        if let Some(epoch) = poll_lifecycle_store.observation_epoch() {
                            epoch.record_tick(tick_snapshot_ok, snap_captured_at_ms, &held_unjudged);
                        }

                        if held_for_restore > 0 {
                            tracing::debug!(
                                held = held_for_restore,
                                phase = ?tick_restore_phase,
                                "session lifecycle poll: holding prior-boot records open pending their boot restore"
                            );
                        }

                        // Continuous, claude-process-anchored session binder
                        // (Phase 2 / G1 + launch-agnostic session binding).
                        // Recovers a live-but-unrecorded session (spawn-record
                        // AND hook both missed — including an absolute-path
                        // `claude.exe` that bypasses the PATH shim entirely)
                        // within one poll interval, while its PTY is still live,
                        // instead of only at the next boot. REUSES this tick's
                        // `snap` (no 2nd process scan) and the steady-state
                        // `needs_reconcile` guard above (skips the disk scan when
                        // every live PTY is already confirmed). Runs even when
                        // `open` was empty — that IS the capture-miss case. The
                        // pass itself resolves each PTY's claude anchor from
                        // `snap` and issues the targeted `--session-id` cmdline
                        // query for the unbound anchors only. Fail-open: every
                        // store / cmdline / snapshot op inside swallows its own
                        // errors, so a failure degrades to "bound nothing this
                        // tick", never a panic that would break the liveness loop.
                        // ONE read of every account's `sessions/*.json` per
                        // tick, on the blocking pool, shared by the bind pass,
                        // the title / re-bind pass and the duplicate-host
                        // detector below (plan 2026-10-21-account-migration-…,
                        // review fix 8). An incomplete read is "no evidence"
                        // to every consumer, never "no rows". (The coord
                        // re-key and identity repair read `provider_rows`
                        // below, their own per-anchor read.)
                        let tick_registry = session::reconcile::read_registry_off_runtime().await;
                        // The tick's live PTYs, projected once for the bind
                        // pass, the provider-registry read and the title pass.
                        // Each pass resolves the claude anchor from the
                        // snapshot it is handed.
                        let live_ptys: Vec<session::reconcile::LivePty> = live
                            .iter()
                            .map(session::reconcile::LivePty::from_info)
                            .collect();
                        // The provider's own `<pid>.json` rows for every live
                        // anchor, read ONCE per tick on the blocking pool (plan
                        // 2026-10-23-a-hookless-resume-…, Phase 1b). A valid
                        // row pre-empts the rung-2 argv id and re-keys the
                        // pane's coord row; anything else re-keys nothing.
                        //
                        // The config-dir repair below decides from the store as
                        // it stood BEFORE this evidence was read, and writes only
                        // while a record still matches that read.
                        //
                        // The live set (open, in-flight and boot-sweep holder
                        // panes; `None` while the sweep's census is out) is read
                        // AFTER the store, so a pane live at the store read is
                        // in it. A record on a pane absent from it MAY be on a
                        // gone pane: the re-key may evict it (a resumed pane over
                        // a dead pane's record), and the store admits that only
                        // for a non-worker record this process never bound or
                        // matched by id (a prior-boot leftover).
                        let pre_evidence =
                            session::reconcile::identity_repair::PreEvidenceSnapshot::take(
                                &poll_lifecycle_store,
                            )
                            .with_live_terminal_set(poll_tm.rebind_live_terminal_ids());
                        let provider_rows =
                            session::reconcile::compute_provider_rows(&live_ptys, &look).await;
                        let actions = if needs_reconcile {
                            let actions = session::reconcile::run_reconcile_pass(
                                &poll_lifecycle_store,
                                &live_ptys,
                                &look,
                                &tick_registry,
                                "periodic",
                            )
                            .await;
                            emit_session_bound(&poll_app_handle, &actions);
                            actions
                        } else {
                            Vec::new()
                        };
                        // Re-keys the pane's coord row: the provider row first,
                        // rung 2 only where the anchor has no valid row (and
                        // restores any refused re-key on the tick cadence).
                        session::coord_identity::apply_reconcile_tick_in_app(
                            &poll_app_handle,
                            &actions,
                            &provider_rows,
                        );

                        // Title convergence (phantom-id plan B6). The OSC title
                        // has been observed to carry the CLI's current ACTIVITY,
                        // not an in-Claude `/rename` — and whatever it carries,
                        // since plan 2026-10-27-click-resume-forks-a-live-
                        // conversation-and-pane-titles-hide-its-identity D3 it
                        // never reaches the record. So this pass is the record
                        // title's only automatic writer — without it the
                        // registry keeps the spawn-time name forever (a restore
                        // then reopens the pane mislabelled). It adopts the
                        // provider's own session name from its live-session
                        // index.
                        //
                        // Deliberately OUTSIDE the `needs_reconcile` guard: that
                        // guard is false precisely when every live PTY is bound
                        // and confirmed — which is exactly the state a session
                        // gets renamed in. Gating this on it would mean it never
                        // ran. Reuses this tick's `snap`; fail-open.
                        //
                        // The same unguarded pass re-binds a CONFIRMED record
                        // whose pane's VALID provider-registry row names a
                        // different session (in-pane /clear, or a rung-3
                        // mis-bind) — plan 2026-10-21-account-migration-…
                        // Phase 4. Its binds reach the tab like the bind pass's.
                        // It is the ONE owner of a confirmed record whose pane
                        // runs another id: it opens a fresh record once the new
                        // id's transcript exists, and the identity repair below
                        // re-keys only UNCONFIRMED records (a confirmed one in
                        // `pre_evidence` is skipped, and the store refuses one
                        // confirmed since), so the two never act on one record.
                        //
                        // The same live set lets the re-bind evict a successor
                        // id's prior-boot record left open on a gone pane (an
                        // operator `/resume` in a confirmed pane after a
                        // restart). Read inside the pass, AFTER its store read —
                        // not `pre_evidence`'s set, which predates it — so a pane
                        // live at that read is in it. The store's own rule
                        // (`evictable_dead_occupant`) is what keeps a pane the
                        // set cannot name from being evicted.
                        let titles_tm = poll_tm.clone();
                        let titles_outcome = session::reconcile::refresh_titles_pass(
                            &poll_lifecycle_store,
                            &live_ptys,
                            &look,
                            &tick_registry,
                            move || titles_tm.rebind_live_terminal_ids(),
                        )
                        .await;
                        emit_session_bound(&poll_app_handle, &titles_outcome.rebinds);

                        // Identity repair (plan 2026-11-16-boot-reconcile-
                        // reverts-…, D2): write each open record's config_dir
                        // from its own pane's valid provider row, and re-key an
                        // UNCONFIRMED record whose pane's row names another
                        // session (plan
                        // 2026-11-27-coord-message-to-cross-account-pane-…). Outside the
                        // `needs_reconcile` guard for the title pass's reason —
                        // a CONFIRMED row is exactly the one the bind pass leaves
                        // alone. Same `provider_rows` as the re-key. A record
                        // this tick's bind wrote is past `pre_evidence`, so it is
                        // settled on the next tick, from fresh evidence. Each
                        // landed repair stamps its tab. One targeted argv read
                        // of the anchors (none when nothing is a candidate) lets
                        // it skip a session another live pane was resumed with.
                        let anchor_argv =
                            session::reconcile::identity_repair::AnchorArgvIds::read(
                                &pre_evidence,
                                &provider_rows,
                            )
                            .await;
                        let repairs = session::reconcile::identity_repair::repair_identities(
                            &poll_lifecycle_store,
                            &pre_evidence,
                            &provider_rows,
                            &anchor_argv,
                        );
                        emit_session_bound_payloads(
                            &poll_app_handle,
                            session::reconcile::identity_repair::repair_bound_payloads(&repairs),
                        );

                        // Duplicate-host report (same plan, Phase 5): a session
                        // id held by two VALID interactive processes is a forked
                        // conversation. Report-only — one warn + one coord
                        // finding per new occurrence; never closes anything.
                        // Unguarded for the same reason as the titles pass, and
                        // reuses this tick's `look` (an unknown table is
                        // UNKNOWN, never "no duplicates").
                        session::duplicate_hosts::run_duplicate_hosts_pass(
                            &poll_lifecycle_store,
                            &live_ptys,
                            &look,
                            &tick_registry,
                        );

                        // Resume adoption (plan 2026-11-27-in-tab-resume-leaves-
                        // the-tab-record-on-its-startup-id, Phase 1): an in-tab
                        // `/resume` swaps the conversation inside the running
                        // `claude`, the provider's pid file follows, and only a
                        // best-effort hook POST told the store. Open, confirm and
                        // stamp the id each pane's OWN valid provider row names,
                        // by compare-and-set against `pre_evidence`. Outside the
                        // `needs_reconcile` guard for the repair's reason (the
                        // pane's row is confirmed, which that guard skips), from
                        // the same rows and argv read. Each adoption re-keys its
                        // tab: the payload is provider-reported.
                        let adoptions = session::reconcile::resume_adoption::adopt_running_ids(
                            &poll_lifecycle_store,
                            &pre_evidence,
                            &provider_rows,
                            &anchor_argv,
                            &live_ptys,
                        );
                        emit_session_bound_payloads(
                            &poll_app_handle,
                            session::reconcile::resume_adoption::adoption_bound_payloads(
                                &adoptions,
                            ),
                        );

                        poll_lifecycle_store.prune(
                            chrono::Utc::now().timestamp_millis(),
                            &live_terminal_ids,
                        );
                    }
                });

                // Process-start-anchored reconcile backstop (session-restore-
                // redesign Phase 4). Runs ONCE near boot, BEFORE the frontend
                // classifies the restorable set: for every live PTY lacking a
                // CONFIRMED record it correlates the child AI process's start
                // time + cwd to the freshest post-start transcript (covering the
                // shim-bypass / absolute-path edge the deterministic path
                // misses), and prunes phantom provisional records (a spawn-time
                // pin for a plain shell that never ran a provider, now with no
                // live process + no transcript) so they never auto-resume.
                // Fail-open: any snapshot/scan failure degrades to a no-op. A
                // short delay lets the restored PTYs register first.
                let reconcile_tm = term_for_session.clone();
                let reconcile_app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    // run_at_boot enriches the claude anchor itself from its
                    // own fresh snapshot.
                    let live: Vec<session::reconcile::LivePty> = reconcile_tm
                        .list()
                        .iter()
                        .map(session::reconcile::LivePty::from_info)
                        .collect();
                    // The boot pass reads the provider rows too, so a pane whose
                    // claude was resumed before this runner started is re-keyed
                    // from its own registry file, not its stale argv.
                    // Read before the provider evidence, for the config-dir
                    // repair's compare-and-set (see the periodic tick).
                    let pre_evidence =
                        session::reconcile::identity_repair::PreEvidenceSnapshot::take(
                            &reconcile_lifecycle_store,
                        )
                        .with_live_terminal_set(reconcile_tm.rebind_live_terminal_ids());
                    let boot_roots: Vec<u32> = live.iter().filter_map(|pty| pty.pid).collect();
                    let boot_look =
                        crate::terminal::graceful_exit::PaneLook::take(&boot_roots).await;
                    let provider_rows =
                        session::reconcile::compute_provider_rows(&live, &boot_look).await;
                    let actions =
                        session::reconcile::run_at_boot(&reconcile_lifecycle_store, live.clone())
                            .await;
                    // Config-dir repair (D2), from the same provider rows. A
                    // record the boot bind (or a migration racing it) wrote is
                    // past `pre_evidence`, so it waits for the periodic tick.
                    let anchor_argv = session::reconcile::identity_repair::AnchorArgvIds::read(
                        &pre_evidence,
                        &provider_rows,
                    )
                    .await;
                    let repairs = session::reconcile::identity_repair::repair_identities(
                        &reconcile_lifecycle_store,
                        &pre_evidence,
                        &provider_rows,
                        &anchor_argv,
                    );
                    // Resume adoption, from the same rows and argv read: a pane
                    // resumed in-tab before this runner started is the same
                    // stranded shape (see the periodic tick).
                    let adoptions = session::reconcile::resume_adoption::adopt_running_ids(
                        &reconcile_lifecycle_store,
                        &pre_evidence,
                        &provider_rows,
                        &anchor_argv,
                        &live,
                    );
                    emit_session_bound(&reconcile_app_handle, &actions);
                    emit_session_bound_payloads(
                        &reconcile_app_handle,
                        session::reconcile::identity_repair::repair_bound_payloads(&repairs),
                    );
                    emit_session_bound_payloads(
                        &reconcile_app_handle,
                        session::reconcile::resume_adoption::adoption_bound_payloads(&adoptions),
                    );
                    session::coord_identity::apply_reconcile_tick_in_app(
                        &reconcile_app_handle,
                        &actions,
                        &provider_rows,
                    );
                });

                // Tier-0 looping-agent supervisor (plan merge-shepherd-fixer,
                // Phase 1): opens/seeds the durable looping-agents registry
                // (built-in Merge Shepherd, ENABLED by default; spawning still
                // needs a coord slot lease), manages it for the control-surface
                // commands, and starts the supervised tick loop (idle-nudge on
                // cadence, context-low / K-cycle fresh relaunch, dead-tab
                // respawn). Placed after the
                // lifecycle store manage so restart re-attach can resolve
                // boot-restored tabs; the loop itself waits a boot-settle delay
                // before its first tick.
                looping_agent_supervisor::start(app.handle());

                // Wind-down executor (plan
                // `2026-09-13-drained-runner-never-reaches-idle`, Phase 4):
                // while coord holds this device DRAINED, close the sessions
                // that are finished and idle past their grace period with a
                // graceful `/exit`, so a drained runner actually reaches idle;
                // on undrain, restart exactly the stewards the drain stopped.
                // Its tick also runs the closer of finished sessions
                // (`session::closing`), whether or not a drain is on.
                // Started after the looping supervisor so the two agree about
                // which tabs exist, and after the lifecycle store is managed
                // (it records each outcome there).
                session::wind_down_executor::start();

                // Continuation finish relay (plan
                // `2026-10-28-finished-gate-continuations-never-free-a-slot-so-the-box-deadlocks-at-the-continuation-cap`,
                // Phase 2): a gate continuation idle past grace whose own gate
                // reads work_completed/work_abandoned gets session_status
                // finished recorded. Its OWN ticker — it must run on an
                // undrained box, where the executor's drain arm does nothing.
                session::continuation_finish_relay::start();

                // Renderer-memory self-watchdog (plan
                // `2026-06-09-runner-renderer-memory-watchdog-and-twin-slo`,
                // Phase 1). Started unconditionally, including in server mode:
                // the sampler and the Phase 3.1 heartbeat telemetry are worth
                // having on every runner, and the self-heal gates itself —
                // `webview_recovery::trigger_ui_recovery` answers
                // `Skipped { why: "server_mode" | "no_main_window" }`, which the
                // watchdog latches so it stops attempting and keeps sampling.
                // Its first sample is one tick (30s default) away, so it does
                // not race the main-window build below.
                renderer_watchdog::start(app.handle().clone());

                // Session-tracking health check (plan 2026-07-03-runner-
                // session-tracking-drift-and-guardrails Phase 3 item 2): every
                // 10 min cross-reference the live claude descendants of this
                // process against the durable open records — WARN + /health
                // `sessionTracking` on any live-but-untracked or tracked-but-
                // dead drift, so this bug class surfaces in minutes instead of
                // a manual process-tree audit.
                let health_tm = term_for_session.clone();
                let health_sm = app
                    .state::<std::sync::Arc<claude_session::SessionManager>>()
                    .inner()
                    .clone();
                tauri::async_runtime::spawn(async move {
                    session::tracking_health::run_periodic(
                        health_tm,
                        health_lifecycle_store,
                        health_sm,
                    )
                    .await;
                });

                // Build/deploy drift (item 3): once at startup + every 15 min,
                // resolve origin/main and diff against the embedded gitSha —
                // surfaced on /health (`mainSha` + `buildDrift`) and a WARN
                // when the running binary is behind, so "shipped but never
                // deployed to the live primary" is visible at a glance.
                tauri::async_runtime::spawn(async move {
                    build_drift::run_periodic().await;
                });

                // Automation-stack health (plan 2026-08-29-merytshost-has-no-
                // display-stack-for-ui-automation, Phase 5): the display
                // binding and the X11 tool lookups are cheap enough to run
                // inline on /health, but the AT-SPI bus probe is a D-Bus round
                // trip, so it runs out-of-band under a hard timeout and
                // publishes its last pass — /health never blocks on it and
                // reports an explicit `unknown` until the first pass lands.
                tauri::async_runtime::spawn(async move {
                    automation_stack::run_periodic().await;
                });

                // Plan §Phase 3/7 — start the coord-sync background loops
                // (drain, heartbeat, Phase 7 handoff receiver, remote attach
                // and create polls). `.setup()` runs synchronously with no
                // ambient Tokio reactor, so these helpers' internal
                // `tokio::spawn` panics ("there is no reactor running, must be
                // called from the context of a Tokio 1.x runtime"). Wrap the
                // starts in `tauri::async_runtime::spawn` so they execute on
                // Tauri's managed runtime — matching the other setup-time
                // spawns below. Handles are intentionally dropped; the tasks
                // run detached for the lifetime of the process.
                //   Phase 7 receiver subscribes to coord's `/ws` Redis fan-out
                //   (`qontinui.sessions.*`) + a one-shot on-(re)connect catch-up
                //   GET, materializing each handoff_request as a child session.
                let loop_registry = registry.clone();
                tauri::async_runtime::spawn(async move {
                    let _drain = loop_registry.coord_sync().start_drain_task();
                    let _heartbeat = loop_registry.coord_sync().start_heartbeat_task();
                    let _handoff_rx = session::handoff::start_receiver_task(
                        loop_registry.clone(),
                        handoff_lifecycle_store,
                    );
                    // Remote-attach grant catch-up on a timer of
                    // `session::attach::POLL_INTERVAL` (plan
                    // `2026-08-31-remote-session-tabs-in-runner-terminal`,
                    // Phase 3c): the push arm rides the handoff receiver's
                    // socket above; this is the poll beside it.
                    let _attach_poll =
                        session::attach::start_poll_task(loop_registry.clone());
                    // The same for remote-CREATE grants (plan
                    // `2026-09-11-headless-runner-parity-from-a-headed-runner`,
                    // Phase 3b).
                    let _create_poll =
                        session::create::start_poll_task(loop_registry.clone());
                });
                app.manage(registry);
                // The AppHandle (set above) and the SessionRegistry (just
                // managed) are what a visible gate continuation needs. Until
                // this runs, `agent_runtime` defers a terminal continuation
                // UNCLAIMED rather than claiming it and failing the spawn —
                // plan `2026-09-17-a-gate-continuation-delivered-before-the-
                // runner-finishes-booting-is-consumed-as-spawn-failed-and-
                // never-retried`.
                tauri_app_handle::mark_runtime_ready();

            }

            // Phase F.1 — register the deep-link `on_open_url` callback so
            // `qontinui://wake?intent=...` URLs delivered by the OS (cold
            // start) or forwarded by the single-instance plugin (warm start)
            // route into the wake handler, which fires an immediate scheduler
            // tick.
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                let app_handle = app.handle().clone();
                app.deep_link().on_open_url(move |event| {
                    let urls: Vec<String> =
                        event.urls().into_iter().map(|u| u.to_string()).collect();
                    wake_handler::handle_deep_link_urls(app_handle.clone(), urls);
                });
            }

            // Pull the typed startup-env snapshot (managed onto state above)
            // so this closure can read launch env vars without re-parsing.
            let setup_launch_env: tauri::State<launch_env::SharedLaunchEnv> = app.state();
            let setup_launch_env = setup_launch_env.inner().clone();

            let server_mode = setup_launch_env.server_mode;
            if server_mode {
                info!("QONTINUI_SERVER_MODE is set - running as headless server (no window, Restate forced on)");
            }

            // ── Programmatic window creation ───────────────────────────
            //
            // The declarative `windows[]` in tauri.conf.json is empty.
            // We create the main window here so that:
            //   - Secondary instances (test runners) get an isolated
            //     WebView2 user-data folder via `.data_directory()`,
            //     preventing profile-lock contention with the primary's
            //     `%LOCALAPPDATA%\com.qontinui.runner\EBWebView`.
            //   - The primary instance gets the exact same config it had
            //     declaratively (maximized, 1400×800, min 1200×700).
            //
            // This replaces the old "create declarative window then
            // destroy-and-recreate for secondaries" approach, which
            // failed because Tauri's declarative window was already
            // holding the default profile lock before .setup() ran.
            {
                use tauri::Manager;

                // Resolve via launch_env so a runner launched standalone
                // (no supervisor setting WEBVIEW2_USER_DATA_FOLDER) still
                // gets the same per-runner profile layout. The launch_env
                // field delegates to crate::instance::webview2_data_dir(),
                // which prefers the env var and falls back to the shared
                // qontinui_types helper. Off Windows: None except under an
                // instance root (a subject's own `<root>/webview`).
                let data_dir: Option<std::path::PathBuf> =
                    setup_launch_env.webview2_user_data_dir.clone();
                let is_secondary = instance::is_secondary();

                if let Some(ref dir) = data_dir {
                    let _ = std::fs::create_dir_all(dir);
                    info!(
                        "Creating window with isolated WebView2 profile (WEBVIEW2_USER_DATA_FOLDER={})",
                        dir.display()
                    );
                }

                // Record the headless decision for the dead-webview recovery
                // path (plan 2026-08-01-runner-dead-webview-is-invisible-to-health,
                // Phases 1a/2). A server-mode runner has NO webview, ever, so
                // `ProcessFailed` subscription and window recreate must both be
                // inert — it must never be conscripted into growing a window it
                // was launched to not have.
                webview_recovery::set_server_mode(server_mode);

                // Always create the window programmatically. tauri.conf.json
                // has "windows": [] so there's no declarative window.
                // This lets us set data_directory() for test runners
                // (isolated WebView2 profiles) using the same code path.
                if server_mode {
                    info!("Skipping main window creation (server mode)");
                    // If Tauri's Win32 event loop exits immediately without any window, fall back
                    // to a hidden 0x0 tool window here. See plan Phase 1.5 validation.
                } else {
                    use crate::window_placement::WindowPlacement;

                    // ── Resolve placement + decorations ────────────────
                    //
                    // Three input paths funnel into one `WindowPlacement`:
                    //   1. Supervisor env vars (QONTINUI_WINDOW_X/Y/W/H/DECORATIONS)
                    //      — set for temp runners (test-*). Read once via
                    //      RunnerLaunchEnv (Item 3) and surfaced as
                    //      typed `window_hints`.
                    //   2. Named-instance config (settings.json
                    //      `runner_instances[name].spawn_placement`) — used
                    //      when QONTINUI_INSTANCE_NAME is set without env-var
                    //      coords.
                    //   3. Default — primary maximizes; bare secondary uses
                    //      the (100, 100) fallback so the window is on-screen.
                    let window_hints = &setup_launch_env.window;
                    let env_pos: Option<(f64, f64)> = match (window_hints.x, window_hints.y) {
                        (Some(x), Some(y)) => Some((x as f64, y as f64)),
                        _ => None,
                    };
                    let env_size: Option<(f64, f64)> =
                        match (window_hints.width, window_hints.height) {
                            (Some(w), Some(h)) => Some((w as f64, h as f64)),
                            _ => None,
                        };
                    // QONTINUI_WINDOW_DECORATIONS=0 forces a borderless
                    // window; default is true (Tauri's default chrome).
                    // Borderless lets a placement land flush with the
                    // monitor's edge — the few-pixel right-of-edge inset
                    // people see with chrome on is the OS window border.
                    let env_decorations = window_hints.decorations;

                    // Named-instance fallback: only kicks in when the
                    // supervisor didn't push a placement via env vars.
                    let named_placement = if env_pos.is_none() && is_secondary {
                        std::env::var("QONTINUI_INSTANCE_NAME").ok().and_then(|name| {
                            crate::settings::get_runner_instances()
                                .into_iter()
                                .find(|c| c.name == name)
                                .and_then(|c| c.spawn_placement)
                                .and_then(|p| {
                                    match crate::spawn_placement::resolve_to_global_physical(
                                        app.handle(),
                                        &p,
                                    ) {
                                        Ok(r) => {
                                            info!(
                                                "Named runner '{}' resolving own placement: {} → ({}, {}) {}x{}",
                                                name, r.monitor_label, r.global_x, r.global_y, r.width, r.height,
                                            );
                                            Some((r, p.decorations))
                                        }
                                        Err(e) => {
                                            warn!(
                                                "Named runner '{}' placement resolution failed: {}",
                                                name, e
                                            );
                                            None
                                        }
                                    }
                                })
                        })
                    } else {
                        None
                    };

                    let resolved_pos = env_pos.or_else(|| {
                        named_placement
                            .as_ref()
                            .map(|(r, _)| (r.global_x as f64, r.global_y as f64))
                    });
                    let resolved_size = env_size.or_else(|| {
                        named_placement
                            .as_ref()
                            .map(|(r, _)| (r.width as f64, r.height as f64))
                    });
                    let resolved_decorations = env_decorations.or_else(|| {
                        named_placement.as_ref().and_then(|(_, d)| *d)
                    });

                    let initial_size = resolved_size.unwrap_or((1400.0, 800.0));

                    let placement = if let Some((x, y)) = resolved_pos {
                        info!(
                            "Window placement: positioned at ({}, {}) size ({}, {})",
                            x, y, initial_size.0, initial_size.1
                        );
                        WindowPlacement::Positioned {
                            x: x as i32,
                            y: y as i32,
                            w: initial_size.0 as u32,
                            h: initial_size.1 as u32,
                        }
                    } else if is_secondary {
                        WindowPlacement::SecondaryDefault
                    } else {
                        WindowPlacement::Maximized
                    };

                    // The whole builder chain (title, sizes, decorations, the
                    // `no-store` index header, the renderer-throttling browser
                    // args, the isolated WebView2 profile, the
                    // `window.__QONTINUI_PORT__` injection and the placement)
                    // lives in ONE place — `webview_recovery::build_main_window`
                    // — because the dead-webview recovery path has to build the
                    // *same* window again after a WebView2 browser-process
                    // death. Duplicating the chain there would let the
                    // recovered window silently drift from the real one.
                    let spec = webview_recovery::MainWindowSpec {
                        data_dir: data_dir.clone(),
                        initial_size,
                        decorations: resolved_decorations.unwrap_or(true),
                        placement,
                        is_secondary,
                    };

                    window_freeze_notice::introduce_to_windows(&app.config().identifier);

                    let page = app.handle().clone();
                    let tell = move |held_up| {
                        let event = qontinui_runner_lib::command_lane::HELD_UP_EVENT;
                        if let Err(error) = tauri::Emitter::emit(&page, event, held_up) {
                            warn!(%error, event, "could not tell the page");
                        }
                    };
                    qontinui_runner_lib::command_lane::start(tell, || {
                        logging::retract_last_crash_dump("command panic");
                    });
                    let page = app.handle().clone();
                    let asked = qontinui_runner_lib::command_lane::ASK_EVENT;
                    tauri::Listener::listen_any(app.handle(), asked, move |_| {
                        qontinui_runner_lib::command_lane::global().tell_if_held_up(true);
                        window_freeze_notice::tell_again(&page);
                    });

                    boot_stage::stamp(boot_stage::BootStage::MainWindowBuild);
                    match webview_recovery::build_main_window(app.handle(), &spec) {
                        Ok(win) => {
                            // Phase 1a: subscribe to WebView2 `ProcessFailed` so a
                            // browser/renderer process death is a PUSH notification
                            // at the moment of failure rather than something only a
                            // stale heartbeat can infer. Best-effort — a failure to
                            // attach is logged and the heartbeat backstop covers it.
                            webview_recovery::attach_process_failed_handler(&win);

                            // Cache the main window's HWND ONCE, here, on the UI
                            // thread. `Window::hwnd()` is an unbounded event-loop
                            // getter (`tauri-2.12.5/src/window/mod.rs:1765` →
                            // `getter!` → `rx.recv()` with no timeout) — harmless
                            // on this thread, where `send_user_message`
                            // short-circuits to a direct inline call, and fatal
                            // from a native-hang detector, which would park on the
                            // very loop it exists to observe. The cached `isize`
                            // is what `ui_thread_probe::main_hwnd()` hands out.
                            // See plan
                            // 2026-08-19-runner-blocked-ui-thread-cannot-be-closed
                            // Phase 4 step 1, trap 1.
                            #[cfg(windows)]
                            match win.hwnd() {
                                Ok(hwnd) => ui_thread_probe::set_main_hwnd(hwnd.0 as isize),
                                Err(e) => warn!(
                                    "Could not cache the main window HWND at startup \
                                     ({e}) — the native-liveness probe will fall back \
                                     to an EnumWindows sweep"
                                ),
                            }
                        }
                        Err(e) => {
                            // Fatal on purpose, and now covers one more case
                            // than it used to: `build_main_window` folds its
                            // post-build webview probe into this `Err`, so a
                            // main window that came up with NO webview aborts
                            // startup instead of running blind behind a window
                            // that can never render anything.
                            //
                            // What that costs, recorded because it is a real
                            // trade and not a free win: this `return` leaves
                            // the setup closure BEFORE the MCP API server is
                            // spawned (below, ~"Start MCP API server in
                            // background"), so the process exits with nothing
                            // listening on the API port. Previously a hollow
                            // main window still served `/health` and the UI
                            // Bridge, so the supervisor-visible signature was
                            // "up but errored"; it is now "gone" — a spawn
                            // failure with no port to probe. That is the
                            // honest signature for a runner that can never
                            // render its UI (an errored-but-listening runner
                            // still gets discovered and handed work), but it
                            // does mean the diagnostic surface for this class
                            // is the LOG line above, never an HTTP probe.
                            error!("Failed to create main window: {}", e);
                            return Err(e.into());
                        }
                    }

                    // Phase 2: recreate persisted pop-out terminal windows now
                    // that the main window is up. Best-effort by contract — never
                    // blocks startup; a per-window build failure is logged and
                    // skipped. Only runs in windowed mode (inside this `else`), so
                    // server/headless instances never spawn pop-outs.
                    let restored = commands::terminal_windows::restore_pop_out_windows(
                        app.handle(),
                        &app.state::<std::sync::Arc<window_assignments::WindowAssignments>>(),
                    );
                    if restored > 0 {
                        info!(restored, "Recreated pop-out terminal windows on boot");
                    }
                }
            }

            // SQLite→PG data migration removed (migration complete, PG is primary)

            // Start MCP API server in background BEFORE any synchronous bridge/seed
            // work below. Spawning early lets /health bind and respond during the
            // WebView2 cold-profile init that follows, preventing supervisor health
            // probes from timing out on temp runners. The server only needs the
            // captures made above (mcp_app_state, mcp_rag_state, api_port,
            // mcp_instance_manager), all of which are populated earlier in main().
            let api_port = crate::mcp::types::get_mcp_api_port();
            info!("Starting MCP API server on port {}", api_port);
            let mcp_app_handle = app.handle().clone();
            let mcp_instance_manager = app.state::<Arc<instance_manager::InstanceManager>>().inner().clone();
            boot_stage::stamp(boot_stage::BootStage::ApiServerSpawn);
            let pre_bind_delay = test_pre_bind_delay();
            tauri::async_runtime::spawn(async move {
                // `debug-hooks` fault injection: delay the BIND, not the
                // monitor and not the UI thread — so the sleep is inside the
                // server task, on the async runtime, never on `.setup`.
                if let Some(delay) = pre_bind_delay {
                    tokio::time::sleep(delay).await;
                    warn!(
                        delay_ms = delay.as_millis() as u64,
                        "QONTINUI_TEST_PRE_BIND_DELAY_MS: pre-bind delay elapsed; starting the \
                         MCP API server now"
                    );
                }
                info!("MCP API server task starting...");
                match mcp_api::start_server(mcp_app_state, mcp_rag_state, mcp_app_handle, api_port, mcp_instance_manager).await {
                    Ok(_) => info!("MCP API server stopped normally"),
                    Err(e) => error!("MCP API server error: {}", e),
                }
            });

            // Upgrade probation (plan 2026-11-24-runner-upgrades-itself-daily-
            // keeping-sessions-alive-with-no-outage-and-automatic-rollback,
            // Phase 5): when an in-flight upgrade names THIS build as its
            // to-sha, prove it before the rollback guard fires; then report
            // any concluded upgrade coord has not heard about. A no-op when
            // no upgrade record exists.
            runner_upgrade::probation::spawn_at_boot(app.handle().clone(), api_port);

            // The 3s `ui-bridge-ping` emitter, on its OWN OS thread — never a
            // tokio task. It used to be a `tokio::spawn` in
            // `mcp_api::create_router`, which put it on `app-rt`: when
            // `app-rt`'s workers were parked in synchronous process creation
            // the ping stopped for minutes and `/health` called a pumping UI
            // wedged. Started here — beside the API server spawn, so at the
            // same point in boot as before, and ahead of the synchronous
            // bridge/seed work below — but NOT from the router, because
            // independence from the API runtime is the point (plan
            // 2026-10-19-runner-ui-wedge-signal-fires-when-the-app-runtime-is-starved-by-process-spawns,
            // Phase 1). Idempotent per process.
            match ui_ping::start_ui_ping_thread(app.handle().clone()) {
                Ok(started) => info!(?started, "ui-bridge-ping thread"),
                Err(e) => error!(
                    error = %e,
                    "the ui-bridge-ping thread did not start — the native-UI verdict will read ping_not_emitted (UNKNOWN), not wedged"
                ),
            }

            // Scan for crash dumps written by the previous process. Run in
            // parallel with the MCP server spawn above — the scan is a
            // read-only disk walk + ~1 file parse and completes in ms, so we
            // don't bother awaiting it before accepting /health requests.
            // Worst case: a request that lands in the first few ms after
            // startup sees `recent_crash: null` and then the next one flips
            // to the populated value.
            tauri::async_runtime::spawn(async move {
                let dir = crate::logging::get_crash_dump_dir();
                crash_dump_app_state.crash_dumps.scan_on_startup(&dir).await;
            });

            // Clear runner log files from previous session
            executor::FileLogger::clear_logs();
            dom_capture::DomCaptureLogger::clear_captures();
            // Clear logging.rs-managed files that FileLogger doesn't cover
            let dev_logs = crate::paths::get_dev_logs_dir();
            // `ai-output.jsonl.1` is the rotation sidecar — readers now consume
            // it, so a startup clear that skipped it would both leave up to
            // 50 MB unreclaimed and resurrect the previous session's output.
            for filename in [
                "runner-render.jsonl",
                "ai-output.jsonl",
                "ai-output.jsonl.1",
            ] {
                let path = dev_logs.join(filename);
                if path.exists() {
                    if let Err(e) = std::fs::remove_file(&path) {
                        warn!("Failed to clear {}: {}", filename, e);
                    }
                }
            }
            info!("Cleared previous runner log files");

            // Seed default log sources if none configured
            settings::seed_default_log_sources_if_empty();

            // Seed demo workflows on first launch (if no demo workflows exist)
            {
                let seed_pg = app
                    .state::<Arc<crate::commands::AppState>>()
                    .pg_db
                    .clone();
                demo_workflows::seed_demo_workflows_if_needed(&seed_pg);

                // Slash command sync and built-in issue pattern seeding removed — all persistence now via PgDb.
            }

            // Window starts maximized via programmatic builder above

            // Initialize bridge manager for multi-bridge support
            // This replaces the legacy single python_bridge with a manager that can handle
            // multiple concurrent bridges (GUI + headless modes)
            info!("Initializing bridge manager");
            let app_state = app.state::<Arc<AppState>>();
            let bridge_manager = Arc::new(executor::BridgeManager::new(app.handle().clone()));

            // Check for headless-only mode from environment variable
            // This is intended for server deployments where GUI is not available
            let headless_only_env = std::env::var("QONTINUI_HEADLESS_ONLY")
                .map(|v| v == "1" || v.to_lowercase() == "true")
                .unwrap_or(false);
            let headless_only = server_mode || headless_only_env;

            if headless_only {
                info!(
                    "Headless-only mode enabled (server_mode={}, QONTINUI_HEADLESS_ONLY={})",
                    server_mode, headless_only_env
                );
                bridge_manager.set_headless_only(true);
            }

            {
                let app_state_for_bridge = app.state::<Arc<AppState>>().inner().clone();
                tauri::async_runtime::block_on(async {
                    let mut guard = app_state_for_bridge.bridge_manager.lock().await;
                    *guard = Some(bridge_manager.clone());
                });
            }
            info!("Bridge manager initialized (headless_only={})", headless_only);

            // Auto-start Python executor for screenshot capture and other features
            // In headless-only mode, creates a headless bridge instead of GUI bridge
            // In normal mode, creates the default GUI bridge via bridge manager
            if headless_only {
                info!("Headless-only mode: skipping default bridge creation (create bridges on-demand via API)");
            } else {
                info!("Auto-starting Python executor via bridge manager");
                tauri::async_runtime::block_on(async {
                    match bridge_manager.get_or_create_default_bridge().await {
                        Ok(bridge_id) => {
                            info!("Python executor auto-started successfully (bridge_id={})", bridge_id);
                        }
                        Err(e) => {
                            error!("Failed to auto-start Python executor: {}", e);
                            error!("Screenshot capture and other features will not work until the executor is started");
                            // Don't fail app startup, just log the error
                        }
                    }
                });
            }

            // Initialize extraction executor (starts on-demand when first extraction is requested)
            info!("Initializing extraction executor (will start on-demand)");
            let mut extraction_lock = crate::safe_lock::safe_lock_or_recover(&app_state.extraction_executor, "extraction_executor");
            let extraction_executor = executor::ExtractionExecutor::new(app.handle().clone());
            *extraction_lock = Some(extraction_executor);
            drop(extraction_lock);

            // MCP API server already spawned earlier (before bridge/seed work) so
            // that /health binds during WebView2 cold-profile init.

            // Start heartbeat background task for fleet registration
            heartbeat::start_heartbeat(heartbeat_app_state);

            // Legacy headless/back-end email/password auto-login REMOVED
            // (Cognito-legacy-auth teardown). The web backend is Cognito-only;
            // there is no `/jwt/login` for a headless temp runner to call, and
            // Cognito PKCE inherently requires a browser. Supervisor-spawned
            // runners now reach Tier 2 via the browser/SSO Cognito sign-in
            // (`commands::auth::cognito_sign_in`) like any other runner; once a
            // device-JWT is persisted, the device-JWT refresher keeps it fresh.

            // Phase 3 — web-backend integration is now driven entirely by
            // the unified WebSocket relay (`crate::mcp::backend_relay`).
            // The relay is launched from `mcp_api::start_server` once
            // `Arc<ApiState>` is available; it reads `WebIntegrationSettings`
            // on every reconnect and observes `ServerModeState::shutdown()`
            // for hot-reload. There is no separate HTTP register/heartbeat
            // loop in this phase.

            // Register this runner in the PostgreSQL instance registry.
            // Primary registers itself; secondaries register via heartbeat to the primary.
            if !instance::is_secondary() {
                let im = app.state::<Arc<instance_manager::InstanceManager>>().inner().clone();
                let startup_pg = app.state::<Arc<commands::AppState>>().pg_db.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    im.register_self_as_primary().await;
                    // Clean up stale entries from previous sessions
                    instance_health::startup_cleanup(&startup_pg).await;
                });

                // Start background health monitor for secondary instances
                let health_pg = app.state::<Arc<commands::AppState>>().pg_db.clone();
                let health_im = app.state::<Arc<instance_manager::InstanceManager>>().inner().clone();
                instance_health::start_instance_health_monitor(health_pg, health_im);

                // The runner-owned Claude CLI updater (plan
                // `2026-10-20-account-migration-respawn-dies-during-cli-reinstall-churn`,
                // Phase 2): every runner-spawned `claude` runs with
                // DISABLE_AUTOUPDATER=1, so this is what keeps the box's CLI
                // current. Primary only: installing is a machine-wide duty and two
                // runners on one box would race each other's installs.
                tauri::async_runtime::spawn(async move {
                    claude_cli_update::run_periodic().await;
                });
            }

            // Start scheduler service in background (skip for secondary instances to avoid duplicate executions)
            if instance::is_secondary() {
                info!("Secondary instance — skipping scheduler service");
            } else {
                info!("Starting scheduler service");
                let scheduler_app_state: Arc<commands::AppState> =
                    app.state::<Arc<commands::AppState>>().inner().clone();
                let scheduler_pg = scheduler_app_state.pg_db.clone();
                tauri::async_runtime::spawn(async move {
                    // Wait briefly for MCP API server to bind
                    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                    scheduler_service::start_scheduler_service(scheduler_pg, scheduler_app_state)
                        .await;
                });
                // Same gate as the scheduler: only the primary turns coord's
                // recurring-agent declarations into managed scheduler tasks
                // (plan 2026-10-29-recurring-agents-declared-in-coord-reconciled-by-runner D5).
                let reconciler_pg = app.state::<Arc<commands::AppState>>().pg_db.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                    recurring_agent_reconciler::start(reconciler_pg);
                });
            }

            // Conductor restart-resume: relaunch every `running` orchestration
            // run THIS instance owns, settling the workers that died with the
            // previous process first. Runs on secondaries too — ownership is
            // per instance, so a temp runner resumes its own runs and never
            // the primary's (they share one embedded PG cluster). Plan
            // `2026-09-23-conductor-e2e-phase1-defects`, Phase 2.
            if crate::database::pg::pg_available_since_boot() {
                let resume_state: Arc<commands::AppState> =
                    app.state::<Arc<commands::AppState>>().inner().clone();
                let resume_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    // Same settle delay the scheduler takes: let the MCP API
                    // bind before workers that report through it are spawned.
                    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                    // One-shot: a runtime PG blip at this moment would make
                    // every resume read fail fast and the runs would never be
                    // resumed. Give the breaker a bounded chance to close.
                    if !resume_state
                        .pg_db
                        .pool()
                        .wait_available(tokio::time::Duration::from_secs(30))
                        .await
                    {
                        tracing::warn!(
                            "conductor restart-resume: PostgreSQL unavailable for 30 s after boot; \
                             owned runs are NOT resumed this process"
                        );
                        return;
                    }
                    orchestration_loop::loop_engine::resume_owned_runs(
                        resume_state.orchestration_loops.clone(),
                        resume_handle,
                        resume_state.pg_db.clone(),
                    )
                    .await;
                });
            }

            // Phase 1.5 — transcript-tail populator. Watches Claude CLI's
            // per-session JSONL transcripts and writes Edit/Write/MultiEdit
            // touches into `project.session_touched_files` so the per-terminal
            // commit traffic light has rows to read for PTY-launched AI tabs
            // (the dominant launch path; SDK chat sessions populate via
            // `auto_register_file` and don't need this watcher).
            {
                let tw_pg = app.state::<Arc<commands::AppState>>().pg_db.clone();
                let tw_app_handle = app.handle().clone();
                // Resolve the runner-tracked workspace root (best-effort).
                let workspace_paths: Vec<String> =
                    match crate::mcp::shared::get_workspace_paths_internal() {
                        Ok((root, _, _)) => vec![root.to_string_lossy().to_string()],
                        Err(e) => {
                            tracing::warn!(
                                "transcript_watcher: get_workspace_paths_internal failed: {}",
                                e
                            );
                            Vec::new()
                        }
                    };
                // Commit ↔ session lineage push-report (Population path 2): the
                // watcher reuses the AiCoordRegistrar's outbox to enqueue
                // `commit_report` rows on observed `git push`es.
                let tw_registrar = app
                    .try_state::<Arc<claude_session::coord_register::AiCoordRegistrar>>()
                    .map(|s| s.inner().clone());
                // Session repository Phase 2: the watcher is also the tailer's
                // read path. `try_state` (not `state`) because the tailer is
                // only managed on the branch where the session outbox opened —
                // an ephemeral-fallback boot still gets its touched-files
                // watcher, just without cloud transcript sync.
                let tw_tailer = app
                    .try_state::<Arc<session::session_transcript_tailer::SessionTranscriptTailer>>()
                    .map(|s| s.inner().clone());
                // Tail lifecycle knobs (idle park, parked retention) are
                // spawn-time: read once here, never re-read by the watcher.
                let tw_settings = crate::settings::get_transcript_watcher_settings();
                if let Err(e) = crate::terminal::transcript_watcher::start_transcript_watcher(
                    tw_app_handle,
                    tw_pg,
                    workspace_paths,
                    tw_registrar,
                    tw_tailer,
                    tw_settings,
                ) {
                    tracing::warn!("transcript watcher failed to start: {}", e);
                }
            }

            // Auto-load the default state machine into the Python bridge so
            // that `POST /state-machine/navigate` and other bridge-dispatched
            // endpoints work immediately after startup without requiring a
            // manual click on the State Machine page's "Load into Runtime"
            // button. Best-effort — never blocks startup, never panics.
            {
                let sm_app_state: Arc<commands::AppState> =
                    app.state::<Arc<commands::AppState>>().inner().clone();
                tauri::async_runtime::spawn(async move {
                    crate::mcp::state_machine::auto_load_default_state_machine(&sm_app_state).await;
                });
            }

            // Start the state-discovery drift detector (Step 6). Scores recent
            // co-occurrence observations against the currently loaded compiled
            // SM every 10 min, persists to `state_discovery_drift_scores`, and
            // logs a WARN when fit_score has been below 0.9 for 3 windows in a
            // row. Fire-and-forget: a transient failure inside the loop is
            // logged and the next tick runs normally; process death kills the
            // task cleanly.
            {
                let drift_app_state: Arc<commands::AppState> =
                    app.state::<Arc<commands::AppState>>().inner().clone();
                tauri::async_runtime::spawn(async move {
                    crate::state_discovery::run_drift_detector(drift_app_state).await;
                });
            }

            // Start the state-discovery derive loop. Derives states ONCE,
            // GLOBALLY (spec_id = None → artifact written with spec_id NULL,
            // which is what `spec_authoring::load_latest_global_artifact`
            // selects) on a nightly cadence, after a one-hour initial delay so
            // startup finishes first. Overridable via
            // QONTINUI_STATE_DERIVE_{INTERVAL,INITIAL_DELAY}_SECS and
            // QONTINUI_STATE_DERIVE_WINDOW_DAYS.
            //
            // This lives in the runner, not the dev-only supervisor: the
            // supervisor's flywheel cron ran the identical global derivation
            // once per registered app (N byte-identical artifacts per night)
            // and only the operator has a supervisor at all, so no ordinary
            // user ever got derivation. Same fire-and-forget contract as the
            // drift detector above.
            //
            // EVERY instance runs this setup and the runner is explicitly
            // multi-instance (secondaries on :9877+, same box, same Postgres),
            // so the loop must not be trusted to be singular just because it is
            // spawned once here. It guards itself: a Postgres advisory lock
            // keeps one writer across instances *and* machines, and a
            // persisted-cadence check off `state_discovery_artifacts` keeps the
            // schedule wall-clock rather than restart-relative. See
            // `state_discovery::derive::DERIVE_LOCK_KEY`.
            {
                let derive_app_state: Arc<commands::AppState> =
                    app.state::<Arc<commands::AppState>>().inner().clone();
                tauri::async_runtime::spawn(async move {
                    crate::state_discovery::run_derive_loop(derive_app_state).await;
                });
            }

            // Start error monitor service in background
            info!("Starting error monitor service");
            let error_monitor_config = ErrorMonitorConfig::default();

            // Start the service and store the handle in AppState (all within async context)
            let app_state_for_error_monitor = app.state::<Arc<AppState>>().inner().clone();
            tauri::async_runtime::spawn(async move {
                // Start the error monitor service (this spawns the service loop internally)
                let error_monitor_handle =
                    start_error_monitor_async(error_monitor_pg, error_monitor_config).await;

                // Store the handle
                let mut handle_lock = app_state_for_error_monitor.error_monitor_handle.lock().await;
                *handle_lock = Some(error_monitor_handle);
                info!("Error monitor service started and handle stored in AppState");
            });

            if server_mode {
                // Server mode forces Restate on; persist so the block below picks it up.
                if !crate::settings::load_settings().restate.enabled {
                    match crate::settings::update_settings(|s| s.restate.enabled = true) {
                        Ok(()) => info!("Server mode: forced restate.enabled=true"),
                        Err(e) => warn!(
                            "Failed to persist restate.enabled=true for server mode: {}",
                            e
                        ),
                    }
                }
            }

            // Initialize process capture manager
            info!("Initializing process capture manager");
            let app_state_for_pcm = app.state::<Arc<AppState>>().inner().clone();
            let app_handle_for_pcm = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                // Wait for error monitor handle to be ready
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

                let error_monitor = {
                    let handle_lock = app_state_for_pcm.error_monitor_handle.lock().await;
                    handle_lock.clone()
                };
                let error_monitor_arc =
                    Arc::new(tokio::sync::RwLock::new(error_monitor));

                let manager = Arc::new(process_capture::ProcessCaptureManager::new(
                    error_monitor_arc,
                    app_handle_for_pcm,
                ));

                // Load configs from settings and register them
                let mut configs = settings::get_managed_process_configs();

                // Backfill build commands for configs that don't have them yet
                // (ProcessConfigExt trait provides backfill_build_command after
                // the DTO moved to qontinui_types::process_management).
                use crate::process_capture::types::ProcessConfigExt;
                for config in &mut configs {
                    config.backfill_build_command();
                }

                // In dev-mode, upgrade legacy configs, dedupe dev-service ports,
                // and inject missing dev services. Persist if anything changed so
                // the cleanup survives future boots (otherwise duplicates can
                // re-accumulate in settings.json across sessions).
                //
                // The root comes from `workspace_paths` — the crate's one door
                // — not from the deleted `dev_services::find_workspace_root`,
                // whose rung 2 was the inherited cwd and whose predicate had no
                // `.git` check (plan
                // `2026-08-04-remove-hardcoded-machine-paths-from-product-code`,
                // slice 5 Phase 8). Discovery disposition: an unresolved root
                // skips dev-service injection for this boot and says so. It
                // cannot silently inject services rooted at a fabricated path.
                if dev_services::is_dev_mode() {
                    // Resolved once: the success arm uses the path, the failure
                    // arm renders the shared sentence from the same resolution.
                    let workspace_root = crate::workspace_paths::require_workspace_root();
                    if let Ok(workspace) = &workspace_root {
                        let mutated =
                            dev_services::upgrade_and_dedupe_configs(&mut configs, workspace);

                        let missing = dev_services::get_missing_dev_services(workspace, &configs);
                        let injected = !missing.is_empty();
                        if injected {
                            info!(
                                "Dev-mode: injecting {} default dev services for workspace {}",
                                missing.len(),
                                workspace.display()
                            );
                            for svc in &missing {
                                info!("  -> {} (group {}, port {:?})", svc.name, svc.start_group, svc.health_port);
                            }
                            configs.extend(missing);
                        }

                        if mutated || injected {
                            if let Err(e) =
                                settings::replace_managed_process_configs(configs.clone())
                            {
                                warn!(
                                    "Failed to persist dev-service config cleanup: {}. \
                                     Runtime state is still correct but duplicates may \
                                     re-appear on next boot.",
                                    e
                                );
                            } else {
                                info!("Dev-mode: persisted upgraded/deduped/injected configs to settings");
                            }
                        }
                    } else if let Err(why) = &workspace_root {
                        warn!(
                            "Dev-mode: the default dev services \
                             (Docker/backend/frontend/embedding) were NOT injected: \
                             {why} Dev services are injected at boot, so a \
                             change takes effect at the next runner start. \
                             `workspace_paths` has already logged which probe was rejected."
                        );
                    }
                }

                // Inject Restate server if durable execution is enabled
                let restate_settings = settings::load_settings().restate.clone();
                if restate_settings.enabled {
                    if restate_settings.is_external() {
                        info!(
                            "Restate durable execution enabled — using external server at {} / {}; skipping local spawn",
                            restate_settings.admin_url(),
                            restate_settings.ingress_url()
                        );
                    } else {
                        info!("Restate durable execution enabled — preparing server");
                        let app_data_dir = qontinui_runner_lib::instance_env::platform_dir(
                            qontinui_runner_lib::instance_env::PlatformDir::Data,
                        )
                        .unwrap_or_else(|| std::path::PathBuf::from("."))
                            .join("qontinui-runner");
                        match restate::lifecycle::ensure_restate_binary(
                            &restate_settings,
                            &app_data_dir,
                        )
                        .await
                        {
                            Ok(binary_path) => {
                                let restate_config =
                                    restate::lifecycle::build_restate_process_config(
                                        &restate_settings,
                                        &binary_path,
                                        &app_data_dir,
                                    );
                                info!(
                                    "Restate server config: binary={}, health_port={:?}, group={}",
                                    restate_config.command,
                                    restate_config.health_port,
                                    restate_config.start_group
                                );
                                configs.push(restate_config);
                            }
                            Err(e) => {
                                error!("Failed to prepare Restate binary: {} — workflows will use legacy execution", e);
                            }
                        }
                    }
                }

                // Filter out dev_only services in production
                let is_dev = dev_services::is_dev_mode();
                for config in configs {
                    if config.enabled && (is_dev || !config.dev_only) {
                        manager.register(config).await;
                    }
                }

                // Auto-start processes (skip for secondary instances to avoid port conflicts)
                let is_secondary = instance::is_secondary();
                if is_secondary {
                    info!("Secondary instance — skipping managed process auto-start");
                } else {
                    // Reclaim any orphan descendant trees left behind by a
                    // prior runner session that crashed without a graceful
                    // shutdown (Phase 4). PID-reuse-safe via per-PID
                    // creation-time fingerprint; clears the persisted state
                    // file after running so a crash mid-loop doesn't loop.
                    process_capture::orphan_state::reclaim_orphans().await;
                    manager.start_auto_processes().await;
                }

                // Store the manager
                let mut manager_lock = app_state_for_pcm.process_capture_manager.lock().await;
                *manager_lock = Some(manager.clone());
                info!("Process capture manager initialized");

                // After processes are started, start Restate HTTP endpoint and register with server
                if restate_settings.enabled {
                    // Start the Restate service HTTP endpoint (where Restate calls back into)
                    #[cfg(feature = "restate")]
                    {
                        let endpoint_port = restate_settings.service_endpoint_port;
                        let restate_app_state = app_state_for_pcm.clone();
                        let restate_config_storage = match crate::config_storage::ConfigStorage::new() {
                            Ok(cs) => Arc::new(tokio::sync::Mutex::new(cs)),
                            Err(e) => {
                                warn!("ConfigStorage init for Restate failed, using degraded: {}", e);
                                Arc::new(tokio::sync::Mutex::new(
                                    crate::config_storage::ConfigStorage::new_degraded()
                                ))
                            }
                        };
                        tauri::async_runtime::spawn(async move {
                            if let Err(e) = restate::http_endpoint::start_restate_endpoint(
                                endpoint_port,
                                restate_app_state,
                                restate_config_storage,
                            ).await {
                                error!("Restate HTTP endpoint failed: {}", e);
                            }
                        });
                    }

                    // Register our endpoint with the Restate server once both are ready
                    let rs = restate_settings.clone();
                    tauri::async_runtime::spawn(async move {
                        // When using an external Restate server we cannot probe a
                        // local port for it — trust that it's up and skip the wait.
                        let admin_ready = if rs.is_external() {
                            true
                        } else {
                            crate::process_capture::health::wait_for_port_ready(
                                rs.admin_port,
                                std::time::Duration::from_secs(60),
                            )
                            .await
                        };

                        if admin_ready {
                            // Also wait for our service endpoint to be ready
                            if crate::process_capture::health::wait_for_port_ready(
                                rs.service_endpoint_port,
                                std::time::Duration::from_secs(30),
                            )
                            .await
                            {
                                // Register the runner's service endpoint with Restate
                                if let Err(e) = restate::lifecycle::register_service_endpoint(
                                    &rs,
                                    rs.service_endpoint_port,
                                )
                                .await
                                {
                                    error!("Failed to register Restate service endpoint: {}", e);
                                }
                            } else {
                                error!("Restate service endpoint port {} not ready after 30s", rs.service_endpoint_port);
                            }
                        } else {
                            error!("Restate admin port {} not ready after 60s", rs.admin_port);
                        }
                    });

                    // Start health watchdog (no-op when external)
                    restate::lifecycle::spawn_restate_watchdog(
                        manager.clone(),
                        restate_settings.clone(),
                    );
                }
            });

            // Start Doctor health monitoring service in background
            info!("Starting Doctor health monitoring service");
            let app_state_for_doctor = app.state::<Arc<AppState>>().inner().clone();
            let app_handle_for_doctor = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let doctor_config = DoctorConfig::default();
                let (doctor_handle, mut doctor_event_rx) =
                    start_doctor_async(doctor_config).await;

                // Store the handle in AppState
                let mut handle_lock = app_state_for_doctor.doctor_handle.lock().await;
                *handle_lock = Some(doctor_handle);
                info!("Doctor service started and handle stored in AppState");

                // Bridge Doctor events to Tauri frontend events
                drop(handle_lock); // Release lock before entering event loop
                while let Some(event) = doctor_event_rx.recv().await {
                    let event_name = match &event {
                        doctor::DoctorEvent::Warning { .. } => "doctor-warning",
                        doctor::DoctorEvent::Stuck { .. } => "doctor-stuck",
                        doctor::DoctorEvent::Healthy { .. } => "doctor-healthy",
                    };
                    if let Err(e) = tauri::Emitter::emit(&app_handle_for_doctor, event_name, &event) {
                        tracing::warn!("Failed to emit Doctor event: {}", e);
                    }
                }
            });

            // Embedding backfill job removed (SQLite embeddings deprecated, PG handles this)

            // Start auto-yield-on-idle policy task (lock-yield-protocol-plan
            // §Open Q4). Polls every 5s; releases held file locks when the
            // holder has been stdout-idle for `idle_threshold_secs` AND
            // the oldest waiter has been blocked for `min_wait_secs`.
            // Disabled by default; user opts in via Settings → Lock-yield.
            info!("Starting auto-yield-on-idle policy task");
            {
                let app_handle_for_yield = app.handle().clone();
                let app_state_for_yield = app.state::<Arc<AppState>>().inner().clone();
                let session_manager_for_yield = app
                    .state::<Arc<claude_session::SessionManager>>()
                    .inner()
                    .clone();
                executor::auto_yield_policy::spawn(
                    app_handle_for_yield,
                    app_state_for_yield.file_lock_manager.clone(),
                    session_manager_for_yield,
                    app_state_for_yield.event_broadcast.clone(),
                );
            }

            // Start memory consolidation scheduler in background
            info!("Starting memory consolidation scheduler");
            let scheduler_pg = app.state::<Arc<AppState>>().inner().pg_db.clone();
            memory::scheduler::start_memory_scheduler(
                scheduler_pg,
                memory::scheduler::MemorySchedulerConfig::default(),
            );

            // Start the productivity-stack session-file-snapshot pruner.
            // 24h interval; 7-day retention. See
            // `database/pg/session_file_snapshots.rs::SNAPSHOT_RETENTION_DAYS`.
            info!("Starting session-file-snapshot pruner");
            let snapshot_pruner_pg = app.state::<Arc<AppState>>().inner().pg_db.clone();
            crate::database::pg::session_file_snapshots::start_session_snapshot_pruner(
                snapshot_pruner_pg,
            );

            // Review notes left `submitted` by the previous runner process:
            // their targets died with it, so no exit hook will ever settle
            // them. One pass, settling only notes whose target is not live
            // here; safe this early because it never relies on the terminal /
            // session managers being POPULATED (terminal ids are fresh per
            // spawn) — see `start_stranded_note_sweep`.
            crate::mcp::session_review::start_stranded_note_sweep(app.handle().clone());

            // Start the Rust deconflicter loop — §4.1 of
            // plans/2026-05-13-coord-as-deconflicter-plan.md. Consumes
            // the `touch_events_rx` we created alongside AppState's
            // `touch_events_tx`. The loop runs until process exit (the
            // sender lives in AppState; receivers exit cleanly on
            // `RecvError::Closed`).
            info!("Starting Rust deconflicter loop");
            let deconflicter_pg = app.state::<Arc<AppState>>().inner().pg_db.clone();
            let deconflicter_app_handle = app.handle().clone();
            crate::deconflict::DeconflicterLoop::start(
                deconflicter_pg,
                deconflicter_app_handle,
                touch_events_rx,
            );

            // Start dreamer (formal reasoning) scheduler in background
            info!("Starting dreamer scheduler");
            let dreamer_pg = app.state::<Arc<AppState>>().inner().pg_db.clone();
            memory::scheduler::start_dreamer_scheduler(
                dreamer_pg,
                memory::scheduler::MemorySchedulerConfig::default(),
            );

            // Start the tenant memory-synthesis poller (plan
            // 2026-07-11-tenant-memory-v1-1). Consent-gated on
            // `coord_sync_enabled` (default on) — idles with zero network
            // calls while the user has it switched off. Claims synthesis
            // jobs from the web memory API, distills them via the warm
            // Claude provider, and posts results.
            info!("Starting tenant memory-synthesis poller");
            memory::memory_synthesis::start_memory_job_poller();

            // Auto-start MCP servers marked with auto_start in background
            let app_state_for_mcp_auto = app.state::<Arc<AppState>>().inner().clone();
            tauri::async_runtime::spawn(async move {
                let mcp_manager = app_state_for_mcp_auto.mcp_client_manager.lock().await;
                mcp_manager.start_auto_start_servers().await;
            });

            // Cloud relay auto-start is handled in mcp_api.rs where ApiState is available

            // Forward circuit breaker state-change events to the frontend
            let app_handle_cb = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut rx = crate::ai_provider::circuit_breaker::event_receiver();
                loop {
                    match rx.recv().await {
                        Ok(event) => {
                            let _ = tauri::Emitter::emit(&app_handle_cb, "circuit-breaker-change", &event);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!("Circuit breaker event listener lagged by {} events", n);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

            // Check Claude CLI auth status on startup
            let app_handle_for_auth = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                // Small delay to let the frontend initialize
                tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;

                let status = commands::ai_settings::get_cli_auth_status();
                if status.is_cli_provider && status.expired {
                    tracing::warn!(
                        "Claude CLI OAuth token is expired (expired {} minutes ago)",
                        status.minutes_until_expiry.unwrap_or(0).abs()
                    );
                    if let Err(e) =
                        tauri::Emitter::emit(&app_handle_for_auth, "cli-auth-expired", &status)
                    {
                        tracing::warn!("Failed to emit cli-auth-expired event: {}", e);
                    }
                } else if status.is_cli_provider && status.has_credentials {
                    info!(
                        "Claude CLI auth valid ({} minutes remaining)",
                        status.minutes_until_expiry.unwrap_or(0)
                    );
                }

                // Weekly-usage-aware account selection. `pick_best_account`
                // internally checks `account_selection_mode != Manual`
                // and returns immediately otherwise — no need to gate the
                // call here. Refresh the usage snapshot FIRST so the initial
                // pick can rank accounts by weekly-usage pace rather than
                // falling back to cooldown-only ordering.
                info!("Refreshing Claude account usage snapshot at startup...");
                commands::ai_settings::refresh_account_usage_snapshot().await;
                info!("Running account selection at startup...");
                spawn_blocking_tracked(ai_provider::pick_best_account)
                    .await
                    .ok();

                // Keep the usage snapshot fresh for headless / co-pilot-only
                // runners whose Settings/Terminal UI never polls usage. This
                // loop ONLY refreshes the cache — re-picking is deferred to
                // the next unit of AI work (so warm-provider prompt-cache
                // locality within a unit is preserved). Both halves report
                // on every runner: the account half covers a single configured
                // account, or the effective account when no list is configured,
                // while the startup refresh above stays a no-op below two
                // accounts so it never delays the first pick.
                //
                // The immediate first tick is NOT skipped: it is the first
                // prepaid report, run here rather than in the startup call
                // above so the provider round-trip never sits in front of
                // `pick_best_account`. Its account half is served from the
                // probe cache the startup refresh just filled.
                tauri::async_runtime::spawn(async {
                    let mut tick = tokio::time::interval(
                        ai_provider::usage_probe::FLEET_USAGE_REPORT_INTERVAL,
                    );
                    loop {
                        tick.tick().await;
                        commands::ai_settings::refresh_fleet_usage_report().await;
                    }
                });
            });

            // Bootstrap World State Verifier live config from persisted
            // settings. Must run before any agentic verification iteration
            // so the loop picks up the persisted mode/endpoint/model.
            // Falls back to env vars when no persisted settings exist.
            verification::WsvConfig::init_from_persisted();

            // Restore previously-running instances (primary instance only).
            // The session file only exists if the previous process was killed
            // (e.g. by a rebuild) rather than closed intentionally by the user.
            if !instance::is_secondary() {
                let restore_ids = instance_manager::load_and_clear_active_instances();
                if !restore_ids.is_empty() {
                    info!(
                        "Restoring {} previously-active instance(s): {:?}",
                        restore_ids.len(),
                        restore_ids
                    );
                    let im = app.state::<Arc<instance_manager::InstanceManager>>().inner().clone();
                    let app_handle_for_restore = app.handle().clone();
                    tauri::async_runtime::spawn(async move {
                        // Brief delay to let the primary instance finish initializing
                        tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;
                        let configs = settings::get_runner_instances();
                        let mut restored = 0u32;
                        for id in &restore_ids {
                            let Some(config) = configs.iter().find(|c| &c.id == id) else {
                                tracing::warn!(
                                    "Instance '{}' was active but no longer in settings — skipping",
                                    id
                                );
                                continue;
                            };

                            // Wait for the port to become free (previous process may still be dying)
                            if crate::process_capture::health::is_port_in_use(config.port) {
                                info!(
                                    "Port {} still in use, waiting up to 5 s for instance '{}'",
                                    config.port, config.name
                                );
                                let free = spawn_blocking_tracked({
                                    let port = config.port;
                                    move || instance_manager::wait_for_port_free(
                                        port,
                                        std::time::Duration::from_secs(5),
                                    )
                                })
                                .await
                                .unwrap_or(false);
                                if !free {
                                    error!(
                                        "Port {} still occupied — skipping restore of instance '{}'",
                                        config.port, config.name
                                    );
                                    continue;
                                }
                            }

                            match im
                                .launch_instance_with_app(
                                    config,
                                    Some(&app_handle_for_restore),
                                    // UNATTENDED spawn — respect the critical
                                    // floor. Boot-time restore is the single
                                    // worst moment to override it: it launches
                                    // EVERY previously-active instance in a
                                    // loop, so on a box that is already out of
                                    // commit an override would reproduce the
                                    // incident's pile-up by design. A refusal
                                    // is loud and recoverable — the `Err` arm
                                    // below logs at ERROR naming the lane, the
                                    // headroom and the floor, and the operator
                                    // can relaunch any instance from the
                                    // Instances panel (which IS attended) once
                                    // the box has room.
                                    false,
                                )
                                .await
                            {
                                Ok(pid) => {
                                    info!(
                                        "Restored instance '{}' (PID: {}, port: {})",
                                        config.name, pid, config.port
                                    );
                                    restored += 1;
                                }
                                Err(e) => {
                                    error!("Failed to restore instance '{}': {}", config.name, e);
                                }
                            }
                        }

                        // Notify the frontend so the instances panel refreshes immediately
                        if restored > 0 {
                            let _ = tauri::Emitter::emit(
                                &app_handle_for_restore,
                                "runner-instances-restored",
                                &serde_json::json!({ "count": restored }),
                            );
                        }
                    });
                }
            }

            // Clean up old security audit events based on retention policy
            {
                let security_settings = crate::settings::get_security_settings();
                if security_settings.audit_enabled {
                    let pg_for_audit = app.state::<Arc<commands::AppState>>().pg_db.clone();
                    let retention_days = security_settings.audit_retention_days;
                    tauri::async_runtime::spawn(async move {
                        match pg_for_audit.cleanup_old_audit_events(retention_days).await {
                            Ok(deleted) if deleted > 0 => {
                                info!("Audit cleanup: deleted {} events older than {} days", deleted, retention_days);
                            }
                            Ok(_) => {}
                            Err(e) => {
                                warn!("Audit cleanup failed: {}", e);
                            }
                        }
                    });
                }
            }

            // Spawn the process log cleanup loop + orphaned-session cleanup.
            {
                let pg_for_logs = app.state::<Arc<commands::AppState>>().pg_db.clone();
                let pg_for_orphans = pg_for_logs.clone();

                // Capture the cutoff BEFORE spawning the cleanup task. Only
                // sessions started before this timestamp are considered
                // orphans, which protects new sessions created by the current
                // runner's event_loop from being clobbered.
                let orphan_cutoff = chrono::Utc::now();

                // Mark orphaned 'running' sessions as 'failed' on startup.
                // These can only exist if a previous runner died unexpectedly
                // (the event_loop normally updates state on natural exit).
                tauri::async_runtime::spawn(async move {
                    match pg_for_orphans
                        .mark_orphaned_running_sessions_as_failed(orphan_cutoff)
                        .await
                    {
                        Ok(n) if n > 0 => {
                            info!(
                                "Marked {} orphaned 'running' process sessions as 'failed'",
                                n
                            );
                        }
                        Ok(_) => {}
                        Err(e) => {
                            warn!("Failed to clean up orphaned process sessions: {}", e);
                        }
                    }
                });

                tauri::async_runtime::spawn(async move {
                    process_capture::cleanup::run_process_log_cleanup_loop(pg_for_logs).await;
                });
            }

            // Spawn the journey edge-ledger retention loop (plan
            // 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time,
            // Phase 0 decision 2): the runner writes journey edges into its OWN
            // database, which qontinui-web's retention job cannot reach, so the
            // 90-day prune runs here — once shortly after startup, then hourly.
            // Same shape as the retention loops beside it.
            {
                let pg_for_journey = app.state::<Arc<commands::AppState>>().pg_db.clone();
                tauri::async_runtime::spawn(async move {
                    crate::journey::retention::run_journey_edge_retention_loop(pg_for_journey)
                        .await;
                });
            }

            // Spawn the session_touched_files retention loop. That table is
            // append-only by design (commit-time logic enumerates a whole
            // session's file set from it) and its per-session
            // `clear_files_touched` only fires on a successful commit, so
            // abandoned and hand-committed sessions leave rows behind
            // forever. Same shape as the process-log loop above.
            {
                let pg_for_touched_files = app.state::<Arc<commands::AppState>>().pg_db.clone();
                tauri::async_runtime::spawn(async move {
                    database::pg::session_touched_files::run_session_touched_files_cleanup_loop(
                        pg_for_touched_files,
                    )
                    .await;
                });
            }

            info!("Tauri application setup complete");
            boot_stage::stamp(boot_stage::BootStage::SetupComplete);
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                // Phase 1: a pop-out terminal window ("term-N") closing must NOT
                // run the main-window app-quit cleanup below. Reassign its
                // sessions back to "main" (never orphan a PTY), emit the
                // window-closed / session-assignment-changed events, and return.
                // Only the "main" window falls through to the shutdown path.
                let win_label = window.label().to_string();
                let is_main_window = win_label == window_assignments::MAIN_WINDOW_LABEL;

                // Plan `2026-08-19-session-info-dropdown-mount-gaps-remediation`,
                // D3. This used to be a bare `info!("Window close requested")`,
                // which is the log line three silent exits in ten minutes of
                // UI-Bridge driving left behind: it names no window, does not
                // say whether the close will tear the app down, and says
                // nothing about whether the webview had already reported a
                // crash. All three are knowable HERE, and the whole cost of
                // that incident was that none of them was written down.
                //
                // It goes through the EXISTING `debug_lifecycle` channel
                // (`[LIFECYCLE] [SHUTDOWN] …` in `runner-lifecycle.log`)
                // rather than a second one invented for this path. That
                // channel's `log_exit` is only reachable after `app.run()`
                // returns — precisely the path the two hard `process::exit(0)`
                // calls below never take — so the fix is to reach it from the
                // paths that skip it, not to build a parallel log.
                debug_lifecycle::log_lifecycle(
                    "SHUTDOWN",
                    &format!(
                        "Close requested: window={} is_main={} (is_main=true means this \
                         close tears the whole app down) {}",
                        win_label,
                        is_main_window,
                        webview_recovery::shutdown_diagnostics(),
                    ),
                );

                if !is_main_window {
                    // FINDING 10 — this `return` is UNCONDITIONAL, and the
                    // `&& handle_window_close(...)` it replaces was not.
                    //
                    // `handle_window_close` returns `false` whenever the
                    // `WindowAssignments` state is unavailable. Execution then
                    // fell through into the MAIN-window shutdown path below:
                    // `api.prevent_close()` + `window.hide()` on the POP-OUT
                    // (so the pop-out stays alive-but-hidden while the window
                    // the user did not close stays on screen), plus a full app
                    // teardown and a force-exit watchdog — for one terminal
                    // pane being dismissed. The reassignment failure is worth a
                    // log line; it is not worth quitting the application.
                    if !commands::terminal_windows::handle_window_close(
                        window.app_handle(),
                        &win_label,
                    ) {
                        warn!(
                            label = %win_label,
                            "Pop-out close: session reassignment did not run (window \
                             assignments state unavailable). Letting the window close anyway \
                             — falling through here would tear the whole app down."
                        );
                    }
                    return;
                }

                // ── Step 1 — keep the window alive while teardown runs off-thread ──
                //
                // Plan `2026-08-19-runner-blocked-ui-thread-cannot-be-closed`
                // Phase 2. Everything below used to run INLINE on the tao/UI
                // thread: O(sessions) drain, O(terminals) `taskkill` + thread
                // joins, O(live AI processes) serial `taskkill`. While it ran,
                // the native message loop did not pump — which is the reported
                // bug ("the X button does nothing", `Responding: False`).
                //
                // `prevent_close()` and the worker thread below are ONE change
                // and neither is safe alone. Without `prevent_close()` this
                // handler now returns in microseconds, the window is destroyed,
                // `RunEvent::ExitRequested` fires, and
                // `webview_recovery::should_veto_exit` does NOT veto — because
                // `mark_app_quitting()` (a few lines down) has already set the
                // flag it reads. `embedded_pg::stop_on_exit()` then runs,
                // `app.run` returns, and the process exits WHILE THE WORKER IS
                // STILL DRAINING. That is silent data loss, not a cosmetic race.
                api.prevent_close();

                // Phase 2: the main window is closing → the app is going down.
                // Flag the shutdown FIRST so any pop-out `CloseRequested` that
                // fires during teardown PRESERVES its record (restored next
                // boot) rather than removing it, then snapshot every open
                // pop-out's final geometry while the windows still exist.
                //
                // ── These three steps STAY on the UI thread, deliberately ──
                // `capture_open_geometry` in particular MUST NOT move: its
                // per-window queries go through `send_user_message`, which
                // short-circuits to a direct inline Win32 call when it is
                // already on the main thread
                // (`tauri-runtime-wry-2.12.3/src/lib.rs:263-280`). From a
                // worker thread the very same calls become `rx.recv()` with NO
                // timeout and can park forever. They are safe here and only
                // here. All three are O(1)-ish and non-blocking.
                commands::terminal_windows::mark_app_quitting();
                if let Some(wa) =
                    window.try_state::<Arc<window_assignments::WindowAssignments>>()
                {
                    commands::terminal_windows::capture_open_geometry(window.app_handle(), &wa);
                }

                let app_state = window.state::<Arc<AppState>>();

                // The window is prevented from closing, so make it disappear the
                // way the user asked: hide it now (also a `send_user_message`
                // that runs inline on this thread) and let teardown finish
                // behind it. Without this, `prevent_close()` would leave a live
                // window on screen for the whole shutdown budget — a worse
                // version of the bug being fixed.
                if let Err(e) = window.hide() {
                    warn!("Failed to hide main window on close: {}", e);
                }

                // ── Step 2 — arm the force-exit watchdog FIRST, on ONE budget ──
                //
                // The old code armed a 3 s watchdog at the BOTTOM of the
                // handler, so its grace only started counting after the slow
                // part had already finished; it bounded nothing above it. It is
                // armed here instead, so its grace is a real ceiling on
                // user-visible close latency.
                //
                // 3 s is the WRONG number once it moves up: the drain alone is
                // budgeted 8 s, so a 3 s ceiling starting at handler entry would
                // force-exit mid-`git stash create`, mid-`taskkill` or mid-fsync
                // and lose exactly the WIP the drain exists to save. The
                // watchdog therefore uses the ONE explicit budget defined in
                // `shutdown_budget` (worker budget + margin), and the worker
                // below uses the same arithmetic — two clocks with the same
                // assumption instead of four with different ones.
                let force_exit_at = shutdown_budget::FORCE_EXIT_BUDGET;
                let watchdog_label = win_label.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(force_exit_at);
                    // The marker the next boot will classify (plan
                    // 2026-10-28-force-exited-runner-strands-open-sessions-out-
                    // of-the-restore-set, Phase 3): a cut-short teardown leaves
                    // it clean but `teardown_complete=false`.
                    warn!(
                        marker = %session::shutdown_marker::describe_on_disk(
                            &session::shutdown_marker::marker_path()
                        ),
                        "Force-exit watchdog: shutdown did not complete within {}s of the \
                         close request — exiting process",
                        force_exit_at.as_secs()
                    );
                    // D3: name WHICH of the two force-exit routes fired. A
                    // `warn!` alone cannot be told apart from the other one in
                    // a truncated log, and this thread never reaches the
                    // `log_exit` after `app.run()` returns.
                    debug_lifecycle::log_exit(
                        &format!(
                            "Force-exit watchdog: shutdown exceeded {}s after close of \
                             window={} — {}",
                            force_exit_at.as_secs(),
                            watchdog_label,
                            webview_recovery::shutdown_diagnostics(),
                        ),
                        0,
                    );
                    // `process::exit` never runs `RunEvent::Exit`, so drain the
                    // AI-output writer here too — this path is exactly the one
                    // whose tail explains the stall — and stop the embedded
                    // PostgreSQL, which `RunEvent::ExitRequested` would have
                    // stopped on the clean path. An orphaned `postgres` holds
                    // the data dir and the port and blocks the next start.
                    commands::logging::flush_ai_output_log();
                    crate::embedded_pg::stop_on_exit();
                    std::process::exit(0);
                });

                // ── Steps 4-7 — the entire blocking remainder, on ONE thread ──
                //
                // Spawn primitive: a plain `std::thread::spawn`, chosen
                // deliberately. `IsolatedEditContext::drop`
                // (`agent_worktree/isolated_edit.rs:83`) and the fs-observer /
                // edit-effect cleanups all guard on
                // `tokio::runtime::Handle::try_current()`, a guard that already
                // fails on the tao main thread — so coord claim-release is
                // silently skipped at close TODAY.
                // `tauri::async_runtime::spawn_blocking` would run this body
                // inside the tokio runtime and START firing those releases,
                // i.e. the threading fix would silently also change
                // claim-release behaviour. Keeping `std::thread::spawn` makes
                // this change be exactly one change. Turning those releases on
                // is a separate, deliberate follow-up.
                //
                // The sequence itself lives in
                // `mcp::ai_session::emergency_quit::run_teardown` — ONE copy,
                // in today's order. Reordering it could let the exit race ahead
                // of WIP-ref capture and silently lose stashed work.
                let worker_app_handle = window.app_handle().clone();
                let worker_app_state = app_state.inner().clone();
                // Taken HERE, once per main-window `CloseRequested`: the
                // close-request door stages a handoff just before its
                // `window.close()`, and taking it empties the slot, so a
                // later X click can never inherit it. No staged mode (the
                // window X) is `Kill` (plan
                // `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`, D1).
                let close_mode = worker_app_state.pending_close_mode.take();
                debug_lifecycle::log_lifecycle(
                    "SHUTDOWN",
                    &format!("Close mode for this teardown: {close_mode:?}"),
                );
                std::thread::spawn(move || {
                    // ── ONE teardown per process, across BOTH doors ──
                    //
                    // FINDING 9. `emergency_quit`'s latch used to guard
                    // force-close against force-close only, so an in-flight
                    // X-button close plus a `POST /ui-bridge/control/page/
                    // force-close` ran `run_teardown` TWICE, concurrently: two
                    // `TerminalManager::close_all`s, two
                    // `kill_orphaned_ai_processes`, and two `drain::drain`s
                    // that can both pass the `DRAINED` check before either sets
                    // it. Both doors now claim the same latch.
                    //
                    // Losing the claim is not an error and not a reason to
                    // exit here: the other door owns the sequence AND the
                    // exit, and this handler's own force-exit watchdog (armed
                    // above, on the same budget) is still a valid backstop.
                    if !crate::mcp::ai_session::emergency_quit::try_claim_teardown() {
                        warn!(
                            "Window close: a teardown is already running (force-close door) \
                             — not starting a second one; that door owns the exit"
                        );
                        return;
                    }

                    let budget = shutdown_budget::Budget::start(
                        shutdown_budget::WORKER_BUDGET,
                    );

                    // ── The teardown sequence — ONE implementation ──
                    //
                    // Integration step of plan
                    // `2026-08-19-runner-blocked-ui-thread-cannot-be-closed`.
                    // This worker's body used to re-state the whole ordering
                    // inline while `emergency_quit::run_teardown` held a second
                    // copy of the same sequence for the force-close door
                    // (`POST /ui-bridge/control/page/force-close`), which needs
                    // it callable when the event loop will never deliver
                    // `CloseRequested` at all. Two copies of a load-bearing
                    // order drift silently, and a drift here is not cosmetic:
                    // letting the exit race ahead of WIP-ref capture loses
                    // stashed work. There is now exactly one copy.
                    //
                    // The three UI-thread-only steps stay ABOVE, outside this
                    // worker: `mark_app_quitting`, `capture_open_geometry` and
                    // `window.hide()`. `run_teardown` deliberately omits them
                    // (trap 3 of the plan — off the main thread those window
                    // getters stop short-circuiting to an inline Win32 call and
                    // become an untimed `rx.recv()` that can park forever).
                    crate::mcp::ai_session::emergency_quit::run_teardown(
                        &worker_app_handle,
                        &worker_app_state,
                        &budget,
                        close_mode,
                    );

                    // ── Explicit exit request, anchored to WORKER COMPLETION ──
                    //
                    // The old code slept a fixed 1.5 s on a tokio task and then
                    // called `exit(0)` — a clock that started when the HANDLER
                    // returned, i.e. before most of the teardown above had even
                    // begun once it moved off-thread. It is re-anchored here:
                    // the exit is requested when THIS thread is done, and the
                    // hard exit follows one margin later.
                    //
                    // Tauri's automatic "last-window-closed → exit" chain breaks
                    // in this app (WebView2 destroy can hang; long-lived
                    // `tauri::async_runtime::spawn` tasks never complete), so
                    // `app_handle.exit(0)` is called explicitly. It is safe off
                    // the main thread — `AppHandle::exit` → `request_exit` is a
                    // thread-safe `proxy.send_event` — but it is an ENQUEUE, so
                    // it only lands while the loop is healthy. Here it is, by
                    // construction: the close was merely prevented, not blocked.
                    //
                    // The `ASYNC_CLEANUP_GRACE` wait that used to sit here is
                    // the LAST step of `run_teardown` — sleeping again would
                    // double-charge the budget for one grace period.
                    info!(
                        "Shutdown worker finished in {}ms — requesting Tauri app exit",
                        budget.elapsed().as_millis()
                    );
                    worker_app_handle.exit(0);

                    // Last line of defence for THIS thread's own path: if the
                    // event loop does not act on the enqueued exit within one
                    // margin, terminate. The absolute watchdog armed at the top
                    // of the handler covers the other failure mode (this thread
                    // itself wedging), and both use the same arithmetic — a
                    // worker that runs its full budget hits its margin at
                    // exactly `FORCE_EXIT_BUDGET`.
                    std::thread::sleep(shutdown_budget::FORCE_EXIT_MARGIN);
                    warn!(
                        "Tauri did not terminate within {}s of the shutdown worker \
                         finishing — exiting process",
                        shutdown_budget::FORCE_EXIT_MARGIN.as_secs()
                    );
                    // D3: the OTHER force-exit route. Same reason as the
                    // watchdog above — this thread terminates the process
                    // directly and never reaches the post-`app.run()`
                    // `log_exit`, so a shutdown that ends here is invisible in
                    // `runner-exit.txt` unless it writes its own.
                    debug_lifecycle::log_exit(
                        &format!(
                            "Shutdown worker finished but Tauri did not terminate within \
                             {}s — {}",
                            shutdown_budget::FORCE_EXIT_MARGIN.as_secs(),
                            webview_recovery::shutdown_diagnostics(),
                        ),
                        0,
                    );
                    commands::logging::flush_ai_output_log();
                    // Same reason as the watchdog above: a hard exit skips
                    // `RunEvent::ExitRequested`, so PostgreSQL is stopped here
                    // or orphaned.
                    crate::embedded_pg::stop_on_exit();
                    std::process::exit(0);
                });
            }
        })
        .build(tauri::generate_context!())?;

    info!("Tauri application built successfully");
    app.run(|app_handle, event| {
        // The AI-output log is written by a background thread whose sender is a
        // process-lifetime static, so nothing else ever drains it: without this
        // barrier a quit mid-burst silently loses the queued tail — precisely
        // the lines needed to explain why the session ended.
        if let tauri::RunEvent::Exit = event {
            commands::logging::flush_ai_output_log();
            return;
        }
        if let tauri::RunEvent::ExitRequested { api, .. } = event {
            // Dead-webview recovery (plan
            // 2026-08-01-runner-dead-webview-is-invisible-to-health, Phase 2)
            // destroys the main window and immediately rebuilds it. Tauri
            // treats "the last window was destroyed" as an exit request, so
            // letting a swap-provoked request through would terminate the
            // process and every in-flight session — the plan's explicit
            // non-goal.
            //
            // The decision is state-based, not timing-based: a mid-swap flag
            // alone loses the race whenever the event is delivered after the
            // rebuild finishes, which is exactly how the runner killed itself
            // on 2026-08-06. See `webview_recovery::ExitVeto`.
            let veto = webview_recovery::should_veto_exit(app_handle);
            if veto.is_veto() {
                // The swap latch's AGE, so a PERMANENT `VetoSwapInFlight` is
                // legible rather than an unexplained un-exitable process. This
                // is reporting only — `should_veto_exit` decides exactly what
                // it decided before.
                let swap = webview_recovery::window_swap_report();
                info!(
                    reason = veto.as_str(),
                    swap_in_flight_ms = ?swap.in_flight_ms,
                    swap_wedged = swap.wedged,
                    "Exit request vetoed: no shutdown was requested and this exit \
                     is an artifact of a webview-recovery window swap"
                );
                api.prevent_exit();
                return;
            }
            info!(reason = veto.as_str(), "Application exit requested");
            // Phase 2: ensure the shutdown flag is set on ANY exit path (incl.
            // a programmatic `app.exit(0)` that didn't route through the main
            // window's close handler), so pop-out teardown preserves records.
            commands::terminal_windows::mark_app_quitting();
            // Stop the bundled embedded PostgreSQL (if we started one) so no
            // orphaned `postgres` process lingers holding the data dir / port.
            // No-op when running against an external DB.
            crate::embedded_pg::stop_on_exit();
        }
    });

    Ok(())
}
