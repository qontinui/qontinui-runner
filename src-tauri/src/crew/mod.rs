//! Crew support in the runner (plan
//! `2026-12-09-coord-dispatch-placement-is-model-blind-so-spawns-land-on-capped-accounts`).
//!
//! The hub files (`agent_runtime.rs`, `fleet.rs`, the terminal and session
//! limit handlers) reach this module through one-line seams, so what a crew
//! needs from the runner is read here rather than spread through them.
//!
//! - [`account_pin`]: the Claude account coord chose for one gate continuation.
//! - [`limit_event`]: the usage-limit stop posted to coord, and its answer.

pub(crate) mod account_pin;
pub(crate) mod limit_event;
