//! The runner repo's source-scanning guards, as ONE test binary.
//!
//! Each module below was its own file in `tests/`, and so its own link step
//! and its own process in `Run Rust tests`. They read repository text and
//! import no runner code, so nothing needs them apart (plan
//! 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests, Phase 5).
//!
//! They are their own PACKAGE because a target of `runner-repo-tests` would build
//! that package's dev-dependencies, the runner lib among them. Here ci.yml's
//! `repo-invariants` job runs them in minutes, and the ubuntu `test` leg does
//! not run them again (plan
//! 2026-12-06-runner-candidate-ci-runs-its-long-suites-before-its-cheap-checks-so-a-red-candidate-holds-the-lane-longer,
//! Phase 2).
//!
//! A test keeps its name under its module: `coord_auth_pin::<test>`. Run one
//! guard with
//! `cargo-guard.sh test -p runner-repo-lints --test repo_lints <module>`.
//!
//! The modules share one process and run on parallel threads, so a guard here
//! must not change process-wide state (environment variables, the working
//! directory, the panic hook).
//!
//! A new guard is a file in this directory plus a `mod` line here;
//! `repo_tests_layout.rs` fails on a file with no line, which would otherwise
//! never be compiled. A test that needs its own binary is a top-level file in
//! `crates/runner-repo-tests/tests/`, listed with its reason in that same guard.

// Shared with `crates/runner-repo-tests`, by path: this package must not depend
// on that one, which builds the runner.
#[path = "../../../runner-repo-tests/tests/common/mod.rs"]
mod common;

// Names an item of the guard that checks the list below, so dropping that
// guard's own `mod` line is a compile error rather than a silent loss.
const _: fn(&str) -> Vec<&str> = repo_tests_layout::declared_modules;

mod arena_cap_is_mains_first_statement;
mod backend_generator_compose_binds;
mod boot_path_registers_no_tenant_policy_poll;
mod ci_rust_test_steps_split;
mod ci_small_jobs_run_on_the_light_lane;
mod ci_targets_map_covers_every_gating_job;
mod component_effect_fixture;
mod coord_auth_pin;
mod interactive_signout_marker_guard;
mod keychain_call_sites_are_enumerated;
mod lib_doctests_are_not_silently_skipped;
mod oauth_slot_readers_are_allow_listed;
mod repo_tests_layout;
mod runner_self_urls_use_ipv4_loopback;
mod runner_text_never_says_set_qontinui_root;
mod server_mode_flag_precedes_http_listener;
mod sync_tauri_command_no_block_on;
mod tao_arc_patch_active;
mod tauri_commands_are_registered;
mod ui_bridge_tauri_events_test;
mod version_lockstep;
mod workflow_paths_self_inclusion;
mod workspace_assumptions_are_enumerated;
