//! Step Executor Module
//!
//! Provides unified execution of automation steps (workflows, actions, states,
//! screenshots, Playwright tests, AWAS). This is the core execution layer used by:
//! - Run page (single workflow execution)
//! - AI Builder (multi-step execution before AI session)
//! - MCP API (direct step execution)
//!
//! The design principle: multi-step execution is the foundation, and running
//! a single workflow is just a special case (one step of type "workflow").
//!
//! ## Module Structure
//!
//! - `executor` - Main executor implementation (StepExecutor, types, execute methods)
//! - `events` - Tree event emission helpers for action logging
//! - `handlers` - Step handler trait, registry, and all handler implementations
//!
//! ## Architecture
//!
//! Step execution uses a polymorphic handler dispatch system. All 24 step types
//! are implemented as individual handlers in the `handlers/` module:
//!
//! | Category | Handlers |
//! |----------|----------|
//! | **GUI** (7) | workflow, workflow_ref, state, action, gui_action, screenshot, macro |
//! | **Shell/Script** (4) | shell_command, shell, script, playwright |
//! | **Verification** (4) | log_watch, check, check_group, test |
//! | **API/MCP** (2) | api_request, mcp_call |
//! | **AWAS** (5) | awas_discover, awas_execute, awas_check_support, awas_list_actions, awas_extract_elements |
//! | **Other** (1) | prompt |
//!
//! See `handlers/mod.rs` for details on adding new step types.

// Core executor and extracted submodules
pub mod breakpoint;
pub mod dag;
#[allow(clippy::module_inception)]
mod executor;
pub mod executor_types;
pub(crate) mod legacy_steps;
pub mod log_events;
pub mod log_watch;
pub(crate) mod spec_check_phase_result;
pub mod verification_context;
pub(crate) mod verification_execution;

// New modular components (Phase 1-3 of refactoring)
pub mod dry_run;
pub mod events;
pub mod handlers;
pub mod stage_config;
pub mod step_cache;
pub mod step_conversion;
pub mod task_ids;

/// Parser-against-the-real-config tests for `step_injection`, kept here
/// beside the `InjectableStep` impl so the parser names no execution type.
#[cfg(test)]
mod injected_step_tests;

// Re-export everything for backward compatibility.
// External code uses `crate::step_executor::SomeType` — these ensure it still works.
#[allow(unused_imports)]
pub use dag::*;
pub use executor::*;
pub use executor_types::*;
#[allow(unused_imports)]
pub use log_watch::*;
pub use stage_config::StageConfig;
pub use task_ids::{extract_workflow_id_from_task_id, get_parent_task_id, is_sequence_child};
#[allow(unused_imports)]
pub use verification_context::*;
